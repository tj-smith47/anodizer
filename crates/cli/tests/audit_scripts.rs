//! What the audit scanners treat as test code.
//!
//! The scanners under `.claude/scripts/` share one test-region lexer
//! (`lib/test-regions.awk`) with two polarities: `audit-binary-name.sh` and
//! `audit-tag-family.sh` SKIP test code, `audit-test-isolation.sh` and
//! `audit-test-spawn-retry.sh` report only INSIDE it. A regression in that
//! lexer is silent — a scanner keeps exiting 0 while it has stopped looking at
//! half the tree — so each test here runs a scanner over a fixture tree
//! carrying the shapes that broke it before and asserts the whole hit list:
//!
//! * a raw read placed AFTER an inline `#[cfg(test)] mod … { … }` is
//!   production and is reported;
//! * a second attribute between `#[cfg(test)]` and `mod` still opens a region,
//!   so the reads inside it are not;
//! * a process-global mutation or a `git` spawn inside such a module is test
//!   code and is reported, while the same call after the module is not;
//! * a `crates/*/tests/**` integration file and a sibling `tests.rs` or
//!   `<name>_tests.rs` (no `#[cfg(test)]` of their own) are test code in
//!   their entirety.
//!
//! Treating those siblings as test code by NAME is sound only while every
//! such file really is declared under `#[cfg(test)]` by its parent module;
//! `every_named_test_source_is_declared_cfg_test` scans the real tree for that
//! premise.
#![cfg(unix)]
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

use std::path::Path;
use std::process::Command;

use anodizer_core::test_helpers::test_sources::{
    declared_under_test_cfg, is_test_only_cfg, is_test_source_path, test_sources,
};

use tempfile::TempDir;

const LIB_RS: &str = include_str!("fixtures/audit_scripts/lib.rs.txt");
const ATTR_GAP_RS: &str = include_str!("fixtures/audit_scripts/attr_gap.rs.txt");
const REGISTRY_RS: &str = include_str!("fixtures/audit_scripts/registry.rs.txt");
const INTEGRATION_RS: &str = include_str!("fixtures/audit_scripts/integration.rs.txt");
const TESTS_RS: &str = include_str!("fixtures/audit_scripts/tests.rs.txt");
const NAMED_TESTS_RS: &str = include_str!("fixtures/audit_scripts/named_tests.rs.txt");

/// The fixture sources are `.txt` so the workspace's own audits, which scan
/// `*.rs`, never read them as real source.
fn fixture_tree() -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    for (rel, body) in [
        ("crates/demo/src/lib.rs", LIB_RS),
        ("crates/demo/src/attr_gap.rs", ATTR_GAP_RS),
        ("crates/demo/tests/spawn.rs", INTEGRATION_RS),
        ("crates/demo/src/tests.rs", TESTS_RS),
        ("crates/demo/src/named_tests.rs", NAMED_TESTS_RS),
        ("crates/core/src/artifact/registry.rs", REGISTRY_RS),
    ] {
        let path = dir.path().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).expect("fixture dir");
        std::fs::write(&path, body).expect("fixture file");
    }
    dir
}

const LIVE_HOST_CONSTS_RS: &str = include_str!("fixtures/audit_scripts/live_host_consts.rs.txt");
const LIVE_HOST_TESTS_RS: &str = include_str!("fixtures/audit_scripts/live_host_tests.rs.txt");
const LIVE_HOST_READERS_RS: &str = include_str!("fixtures/audit_scripts/live_host_readers.rs.txt");
const LIVE_HOST_FALLBACKS_RS: &str =
    include_str!("fixtures/audit_scripts/live_host_fallbacks.rs.txt");
const LIVE_HOST_SHADOWS_RS: &str = include_str!("fixtures/audit_scripts/live_host_shadows.rs.txt");
const LIVE_HOST_FALLBACKS_TESTS_RS: &str =
    include_str!("fixtures/audit_scripts/live_host_fallbacks_tests.rs.txt");

/// `audit-test-live-host.sh` gets a tree of its own: its first scan fails on
/// any unregistered default-host constant, so a constant placed in the shared
/// fixture would stop the audit before its second scan ever ran.
fn live_host_tree(with_consts: bool) -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    let mut files = vec![("crates/demo/src/tests.rs", LIVE_HOST_TESTS_RS)];
    if with_consts {
        files.push(("crates/demo/src/hosts.rs", LIVE_HOST_CONSTS_RS));
    }
    for (rel, body) in files {
        let path = dir.path().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).expect("fixture dir");
        std::fs::write(&path, body).expect("fixture file");
    }
    dir
}

/// A compiled-in host nobody registered is a way to reach a live registry that
/// the second scan cannot see, so the first scan refuses the tree by name: a
/// declaration whose value rustfmt moved to the next line, a `static`, a
/// `&[&str]` or `[&str; N]` list, a `concat!`, and a `LazyLock<String>` built
/// on one line or in a block of several statements. A loopback default needs
/// no row; a URL written in prose, a host that is only a placeholder and a
/// namespace inside a document literal are not declarations of a host.
#[test]
fn an_unregistered_default_host_constant_stops_the_audit() {
    let dir = live_host_tree(true);
    let (code, out) = run_audit("audit-test-live-host.sh", dir.path());

    assert_eq!(code, 1, "{out}");
    assert!(out.contains("DEMO_PUSH_SOURCE"), "{out}");
    assert!(out.contains("DEMO_WRAPPED_SOURCE"), "{out}");
    for name in [
        "DEMO_STATIC_SOURCE",
        "DEMO_MIRROR_LIST",
        "DEMO_MIRROR_ARRAY",
        "DEMO_CONCAT_SOURCE",
        "DEMO_LAZY_SOURCE",
        "DEMO_BLOCK_SOURCE",
        "DEMO_SUBDOMAIN_SOURCE",
    ] {
        assert!(out.contains(name), "{name}: {out}");
    }
    for name in [
        "DEMO_LOCAL_SOURCE",
        "DEMO_DOC_SOURCE",
        "COMMUNITY_PUSH_SOURCE",
        "DEMO_TEMPLATE_SOURCE",
        "DEMO_XML_DOC",
    ] {
        assert!(!out.contains(name), "{name}: {out}");
    }
}

/// A default host written as a literal fallback in production is invisible to
/// the constant scan, so the audit refuses it by the line its statement starts
/// on, in each spelling: `unwrap_or`, `unwrap_or_else` with the literal on the
/// same line or inside a block on the next, any match arm (`None =>`, `_ =>`,
/// `Ok(None) =>`, `Err(_) =>`, `Err(e) =>`), `map_or`, the literal wrapped in
/// one call (`String::from`, `Url::parse`, `format!`), a closure taking a
/// parameter (`|_|`, `|e|`), an `else` block, `.or(Some(…))`,
/// `.or_else(|| Some(…))`, `get_or_insert` and `get_or_insert_with`, and a
/// `format!` whose placeholder fills only part of the host. A loopback or
/// reserved fallback, a `String::from` that is no fallback, a `format!` whose
/// host is only a placeholder, one in prose and one in test code are not
/// refused.
#[test]
fn a_default_host_written_as_a_literal_fallback_stops_the_audit() {
    let dir = live_host_tree(false);
    for (rel, body) in [
        ("crates/demo/src/base.rs", LIVE_HOST_FALLBACKS_RS),
        (
            "crates/demo/src/base_tests.rs",
            LIVE_HOST_FALLBACKS_TESTS_RS,
        ),
    ] {
        std::fs::write(dir.path().join(rel), body).expect("fixture file");
    }
    let (code, out) = run_audit("audit-test-live-host.sh", dir.path());

    assert_eq!(code, 1, "{out}");
    assert!(
        out.contains("DEFAULT HOST WRITTEN AS A LITERAL FALLBACK"),
        "{out}"
    );
    // A statement is reported at the line it starts on, which for a literal
    // inside a block is the line before the host.
    let reported = [
        ("hub.demo.io", 0),
        ("api.demo.io", 0),
        ("block.demo.io", 1),
        ("none.demo.io", 0),
        ("mapor.demo.io", 0),
        ("from.demo.io", 0),
        ("rpc.demo.io", 0),
        ("underscore.demo.io", 0),
        ("maporelse.demo.io", 0),
        ("format.demo.io", 0),
        ("else.demo.io", 0),
        ("orsome.demo.io", 0),
        ("orelse.demo.io", 0),
        ("{h}.subdomain.demo.io", 0),
        ("okNone.demo.io", 0),
        ("errunderscore.demo.io", 0),
        ("errnamed.demo.io", 0),
        ("urlparse.demo.io", 0),
        ("insertwith.demo.io", 0),
        ("insert.demo.io", 0),
    ];
    for (host, back) in reported {
        let line = at(LIVE_HOST_FALLBACKS_RS, &format!("//{host}")).0 - back;
        assert!(
            out.contains(&format!("crates/demo/src/base.rs:{line}:")) && out.contains(host),
            "{host} at line {line}: {out}"
        );
    }
    assert_eq!(
        hits(&out).len(),
        reported.len(),
        "one line per fallback statement: {out}"
    );
    for host in [
        "127.0.0.1",
        "prose.demo.io",
        "test.demo.io",
        "plain.demo.io",
        "demo.invalid",
        "https://{h}/api",
    ] {
        assert!(!out.contains(host), "{host}: {out}");
    }
}

/// A production function that reads a registered default host, by name or
/// through a resolver HOST_RESOLVER names, must be in that constant's row, so
/// scan 2 judges the tests that drive it. The resolver itself, a registered
/// function, a registered `Type.method`, a reader HOST_NON_REQUEST lists and
/// a wrapped constant alias with a row of its own are not reported; the same
/// method on another type and a wrapped `static` alias with no row are.
#[test]
fn a_default_host_read_outside_its_row_stops_the_audit() {
    let dir = live_host_tree(false);
    std::fs::write(
        dir.path().join("crates/demo/src/readers.rs"),
        LIVE_HOST_READERS_RS,
    )
    .expect("fixture file");
    let (code, out) = run_audit("audit-test-live-host.sh", dir.path());

    assert_eq!(code, 1, "{out}");
    assert!(out.contains("DEFAULT HOST READ OUTSIDE ITS ROW"), "{out}");
    let mut reported: Vec<String> = out
        .lines()
        .filter(|l| l.starts_with("  crates/demo/src/readers.rs:"))
        .map(|l| l.trim().to_string())
        .collect();
    reported.sort();
    let line = |needle: &str| at(LIVE_HOST_READERS_RS, needle).0;
    let mut expected = vec![
        format!(
            "crates/demo/src/readers.rs:{}: demo_direct_reader reads COMMUNITY_PUSH_SOURCE",
            line("pub fn demo_direct_reader")
        ),
        format!(
            "crates/demo/src/readers.rs:{}: demo_resolver_caller reads COMMUNITY_PUSH_SOURCE",
            line("pub fn demo_resolver_caller")
        ),
        format!(
            "crates/demo/src/readers.rs:{}: DemoPublisher.preflight reads COMMUNITY_PUSH_SOURCE",
            line("demo_client: &Client")
        ),
        format!(
            "crates/demo/src/readers.rs:{}: a read of COMMUNITY_PUSH_SOURCE outside any function",
            line("pub static DEMO_ALIAS") + 1
        ),
    ];
    expected.sort();
    assert_eq!(reported, expected, "{out}");
}

/// A test proves it stays local by naming a loopback endpoint in its own body
/// or in a same-file fixture helper it calls, or by stating in a comment what
/// else keeps the run offline. A marker spelled inside a string literal is
/// code and proves nothing, a loopback or `dry_run` named only in a comment
/// proves nothing, and a helper that is not itself a `#[test]` never runs on
/// its own. An entry is driven when it is called (a turbofish included) or
/// handed on by name, never when it is only quoted; a path attribute
/// (`#[test_log::test]`) marks a test; a test is judged by its own body when
/// another module of the file has a test of the same name. A `Type.method`
/// entry is driven when the test names the type and calls the method on a
/// value or through the type; the same method on another type is not the
/// entry.
#[test]
fn a_test_reaching_a_registry_is_reported_and_a_bounded_one_is_not() {
    let dir = live_host_tree(false);
    let (code, out) = run_audit("audit-test-live-host.sh", dir.path());

    let line = |needle: &str| at(LIVE_HOST_TESTS_RS, needle).0;
    let mut expected = vec![
        format!(
            "crates/demo/src/tests.rs:{}: a_comment_naming_the_loopback_bounds_nothing",
            line("fn a_comment_naming_the_loopback")
        ),
        format!(
            "crates/demo/src/tests.rs:{}: an_entry_handed_on_by_name_is_judged",
            line("fn an_entry_handed_on_by_name")
        ),
        format!(
            "crates/demo/src/tests.rs:{}: an_entry_called_with_a_turbofish_is_judged",
            line("fn an_entry_called_with_a_turbofish")
        ),
        format!(
            "crates/demo/src/tests.rs:{}: a_test_under_a_path_attribute_is_judged",
            line("fn a_test_under_a_path_attribute")
        ),
        format!(
            "crates/demo/src/tests.rs:{}: one_name_in_two_modules",
            line("fn one_name_in_two_modules")
        ),
    ];

    let (forged_line, _) = at(LIVE_HOST_TESTS_RS, "fn a_forged_marker_in_a_string_literal");
    let (unbounded_line, _) = at(LIVE_HOST_TESTS_RS, "fn nothing_bounds_the_endpoint_here");
    let (value_line, _) = at(
        LIVE_HOST_TESTS_RS,
        "fn a_registered_method_called_on_a_value",
    );
    let (path_line, _) = at(
        LIVE_HOST_TESTS_RS,
        "fn a_registered_method_called_through_its_type",
    );
    expected.extend([
        format!(
            "crates/demo/src/tests.rs:{forged_line}: a_forged_marker_in_a_string_literal_bounds_nothing"
        ),
        format!("crates/demo/src/tests.rs:{unbounded_line}: nothing_bounds_the_endpoint_here"),
        format!(
            "crates/demo/src/tests.rs:{value_line}: a_registered_method_called_on_a_value_is_judged"
        ),
        format!(
            "crates/demo/src/tests.rs:{path_line}: a_registered_method_called_through_its_type_is_judged"
        ),
    ]);
    expected.sort();
    assert_eq!(hits(&out), expected, "{out}");
    assert_eq!(code, 1, "{out}");
}

/// A test helper carrying an entry's name makes every call of it read as a
/// call of the entry, so such a name could never be registered; the audit
/// refuses the helper by name, and a closure bound to an entry's name or an
/// import renamed to one in the same way. A `#[cfg(test)]` build of the entry
/// itself, marked `live-host-entry:` above an attribute rustfmt wrapped over
/// several lines, sends the same request and is no shadow.
#[test]
fn a_test_helper_named_like_an_entry_point_is_refused() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("crates/demo/src/tests.rs");
    std::fs::create_dir_all(path.parent().unwrap()).expect("fixture dir");
    std::fs::write(&path, LIVE_HOST_SHADOWS_RS).expect("fixture file");
    let (code, out) = run_audit("audit-test-live-host.sh", dir.path());

    assert_eq!(code, 1, "{out}");
    assert!(
        out.contains("ENTRY NAME SHADOWED BY A TEST HELPER"),
        "{out}"
    );
    let line = |needle: &str| at(LIVE_HOST_SHADOWS_RS, needle).0;
    let mut expected = vec![
        format!(
            "crates/demo/src/tests.rs:{}: publish_to_chocolatey",
            line("fn publish_to_chocolatey")
        ),
        format!(
            "crates/demo/src/tests.rs:{}: publish_to_gemfury",
            line("let publish_to_gemfury")
        ),
        format!(
            "crates/demo/src/tests.rs:{}: publish_to_krew",
            line("as publish_to_krew")
        ),
    ];
    expected.sort();
    assert_eq!(hits(&out), expected, "{out}");
}

const PROSE_VOICE_RS: &str = include_str!("fixtures/audit_scripts/prose_voice.rs.txt");
const PROSE_VOICE_SH: &str = include_str!("fixtures/audit_scripts/prose_voice.sh.txt");
const PROSE_VOICE_YML: &str = include_str!("fixtures/audit_scripts/prose_voice.yml.txt");
const PROSE_NAME_RS: &str = include_str!("fixtures/audit_scripts/prose_name.rs.txt");
const PROSE_PLURAL_SH: &str = include_str!("fixtures/audit_scripts/prose_plural.sh.txt");

/// `audit-prose.sh` reports both counts in one run, so each test gets a tree
/// carrying only its own shapes; a shared tree would make either failure block
/// depend on the other's fixture.
fn prose_tree(files: &[(&str, &str)]) -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    for (rel, body) in files {
        let path = dir.path().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).expect("fixture dir");
        std::fs::write(&path, body).expect("fixture file");
    }
    dir
}

/// The author belongs in neither register: a rustdoc `we` ships to users who
/// do not know who that is, an inline one narrates a session. A pronoun in a
/// binding name or a string literal is code; inside a backtick span, a quoted
/// run or a URL it is someone else's text; and `us` inside `status` or
/// `us-east-1` is not a pronoun at all. Shell and workflow comments are scanned whole-line only,
/// because a `#` inside a string or a YAML scalar is data.
#[test]
fn first_person_in_a_comment_is_reported_and_code_or_quoted_prose_is_not() {
    let dir = prose_tree(&[
        ("crates/demo/src/lib.rs", PROSE_VOICE_RS),
        (".claude/scripts/demo.sh", PROSE_VOICE_SH),
        (".github/workflows/demo.yml", PROSE_VOICE_YML),
    ]);
    let (code, out) = run_audit("audit-prose.sh", dir.path());

    let (mirrored, _) = at(PROSE_VOICE_RS, "/// We mirror");
    let (narrated, _) = at(PROSE_VOICE_RS, "// Claude wrote");
    assert_eq!(
        hits(&out),
        vec![
            format!(
                "crates/demo/src/lib.rs:{narrated}: // Claude wrote the loop; the next reader was not there for it."
            ),
            format!("crates/demo/src/lib.rs:{mirrored}: /// We mirror the Cargo.toml branch here."),
        ],
        "{out}"
    );

    let (sh_line, sh_text) = at(PROSE_VOICE_SH, "# We keep the runner");
    let (yml_line, yml_text) = at(PROSE_VOICE_YML, "# Our release workflow");
    assert!(
        out.contains(&format!(".claude/scripts/demo.sh:{sh_line}: {sh_text}")),
        "{out}"
    );
    assert!(
        out.contains(&format!(
            ".github/workflows/demo.yml:{yml_line}: {yml_text}"
        )),
        "{out}"
    );
    assert!(
        !out.contains("trailing comment"),
        "a trailing `#` is not a whole-line comment: {out}"
    );
    assert_eq!(code, 1, "{out}");
}

/// The tree carries no misspelling today, so this test holds the rule
/// without a finding to report: the fixture supplies the hit, and the serde alias
/// that keeps an old config spelling loadable stays exempt because there the
/// spelling is data.
#[test]
fn the_misspelled_tool_name_is_reported_and_the_config_alias_is_not() {
    let dir = prose_tree(&[("crates/demo/src/lib.rs", PROSE_NAME_RS)]);
    let (code, out) = run_audit("audit-prose.sh", dir.path());

    let (misspelled, text) = at(PROSE_NAME_RS, "which is the misspelling");
    assert_eq!(
        hits(&out),
        vec![format!("crates/demo/src/lib.rs:{misspelled}:{text}")],
        "{out}"
    );
    let (aliased, _) = at(PROSE_NAME_RS, "serde(alias");
    assert!(
        !out.contains(&format!("crates/demo/src/lib.rs:{aliased}:")),
        "the config alias spells the old name as DATA: {out}"
    );
    assert_eq!(code, 1, "{out}");
}

/// A count in a script, a workflow, an action or the Taskfile spells its
/// noun for the number, so `file(s)`, `match(es)`, `entr(y|ies)` and
/// `director(ies)` are reported wherever they sit on the line, whatever
/// follows them (`file(s);`, `leg(s))`, `crate(s) {`). A count printed
/// through `plural` is not, and neither is an awk parameter `s` inside an
/// awk program (`function trim(s)`, `length(s)`, `print trim(s)`): a
/// one-line `awk '…'`, one spread over several lines in single or double
/// quotes, a heredoc tagged AWK or a whole `.awk` library. `gawk`, `mawk`
/// and `nawk` open a program as `awk` does, past every option before it (a
/// `-v` value quoted with a space in it, `--awk`, `--lint=fatal`,
/// `--field-separator ':'`, `-W posix`, `--`, gawk's `-i inplace` and
/// `-l ordchr`, and a `-e` or `--source` that takes the program, after a
/// space or `=` or written against it) and onto the next line after a `\`,
/// a `-v` there taking its value from that line. Past a `-f` or `--file`
/// and its program file only the program of a later `-e` or `--source` is
/// read (`gawk -f prog.awk -e '{…}'`), so `awk -f- '{…}'` and
/// `gawk --source= '{…}'`, which hand the quoted text to awk as a data
/// file, are counts. The line that opens an AWK heredoc has its own
/// program read first. An `awk -f lib.awk` line opens no program, so an
/// apostrophe in its comment hides no later line, and a quote before
/// `BEGIN {` opens one only on a line that names awk, so
/// `echo "BEGIN { length(s) of the rows }"` is a count. A bare `BEGIN {`
/// line in an untagged heredoc is prose and opens no program, so a count
/// after it is still read, and `my-awk` is no awk word. Outside a program
/// only a line defining `function <name>(s) {` is code, so
/// `the function file(s) are missing`, `length(s) of the files` and the
/// `echo "the row(s) counted"` piped into an awk program are counts.
#[test]
fn a_plural_in_parentheses_in_a_script_a_workflow_or_the_taskfile_is_reported() {
    let taskfile = "tasks:\n  demo:\n    desc: \"Guard: every categor(ies) entry is read.\"\n";
    let workflow =
        "jobs:\n  demo:\n    steps:\n      - run: printf 'Found %d manifest(s)\\n' \"$n\"\n";
    let action = "runs:\n  steps:\n    - run: echo \"$n shard(s) merged\"\n";
    let dir = prose_tree(&[
        (".claude/scripts/demo.sh", PROSE_PLURAL_SH),
        ("Taskfile.yml", taskfile),
        ("scripts/demo.sh", "echo \"$n object(s) compared\"\n"),
        (".github/workflows/demo.yml", workflow),
        (".github/actions/demo/action.yml", action),
        (".github/actions/demo/run.sh", "echo \"$n file(s) moved\"\n"),
        ("packaging/nfpm/demo.sh", "echo \"$n unit(s) enabled\"\n"),
        (
            ".claude/scripts/lib/demo.awk",
            "function trim(s) { return s }\n{ n = length(s) }\nEND { printf(\"%d row(s)\\n\", n) }\n",
        ),
    ]);
    let (code, out) = run_audit("audit-prose.sh", dir.path());

    let mut want: Vec<String> = [
        "3 file(s)",
        "match(es)",
        "entr(y|ies)",
        "director(ies)",
        "the file(s);",
        "leg(s))",
        "crate(s) {",
        "the function file(s)",
        "length(s) of",
        "the length(s) of",
        "tolower(s) is prose",
        "the length(s) after a grep",
        "the length(s) after a column",
        "BEGIN { length(s) of the rows",
        "the length(s) of the generated rows",
        "my-awk '{ print length(s) }'",
        "the row(s) counted",
        "awk -f- '{ print length(s) }'",
        "gawk --source= '{ print tolower(s) }'",
    ]
    .iter()
    .map(|needle| {
        let (line, text) = at(PROSE_PLURAL_SH, needle);
        format!(".claude/scripts/demo.sh:{line}: {}", text.trim_start())
    })
    .collect();
    want.extend(
        [
            "Taskfile.yml:3: desc: \"Guard: every categor(ies) entry is read.\"",
            "scripts/demo.sh:1: echo \"$n object(s) compared\"",
            ".github/workflows/demo.yml:4: - run: printf 'Found %d manifest(s)\\n' \"$n\"",
            ".github/actions/demo/action.yml:3: - run: echo \"$n shard(s) merged\"",
            ".github/actions/demo/run.sh:1: echo \"$n file(s) moved\"",
            "packaging/nfpm/demo.sh:1: echo \"$n unit(s) enabled\"",
            ".claude/scripts/lib/demo.awk:3: END { printf(\"%d row(s)\\n\", n) }",
        ]
        .map(String::from),
    );
    let mut found: Vec<String> = out
        .lines()
        .filter(|l| l.contains(".sh:") || l.contains(".yml:") || l.contains(".awk:"))
        .map(str::to_string)
        .collect();
    found.sort();
    want.sort();
    assert_eq!(found, want, "{out}");
    assert!(
        out.contains("A COUNT WITH ITS PLURAL IN PARENTHESES"),
        "{out}"
    );
    assert_eq!(code, 1, "{out}");
}

/// The same tree with every count spelled through `plural` is clean.
#[test]
fn a_script_whose_counts_go_through_plural_passes_the_plural_scan() {
    let clean: String = PROSE_PLURAL_SH
        .lines()
        .filter(|l| {
            ![
                "file(s)",
                "match(es)",
                "entr(y|ies)",
                "director(ies)",
                "leg(s)",
                "crate(s)",
                "length(s) of",
                "length(s) after",
                "tolower(s) is prose",
                "my-awk",
                "row(s)",
                "awk -f- ",
                "--source= ",
            ]
            .iter()
            .any(|f| l.contains(f))
        })
        .map(|l| format!("{l}\n"))
        .collect();
    let dir = prose_tree(&[(".claude/scripts/demo.sh", clean.as_str())]);
    let (code, out) = run_audit("audit-prose.sh", dir.path());
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains("every script count is spelled for its number"),
        "{out}"
    );
}

/// A GNU-only option of grep, sed, readlink, date or stat fails on the macOS
/// runner's BSD tools, in a script under any root the audit reads and in the
/// Taskfile. A comment, a line marked `# portable-ok:`, and the forms both
/// implementations read (`sed -i.bak`, one `sed -e` command per expression,
/// `grep -E`, awk, a `\n` handed to `tr` beside a sed) are not findings.
#[test]
fn a_gnu_only_tool_option_in_a_script_is_reported_and_a_portable_form_is_not() {
    let gnu = "\
rate=$(grep -oP 'line-rate=\"\\K[^\"]+' f.xml)
grep --perl-regexp 'x' f
sed -i 's/a/b/' f
joined=$(sed -e ':a' -e '/\\\\$/{N;s/\\\\\\n//;ba}' f)
sed 's/,/\\n/g' f
here=$(readlink -f \"$0\")
when=$(date -d '1 day ago' +%s)
size=$(stat -c %s f)
keys=\"$(printf '%s\\n' \"${LIST[@]}\")\"
run_scanner v -v allow=\"$keys\" -f - f
awk -v x='a
b' 1
lines=$'a\\nb'
awk -v y=\"${lines}\" 1
awk -vz=\"$keys\" 1
bash .claude/scripts/coverage-gate.sh
sh \"$SCRIPT_DIR/x.sh\"
awk '{ sub(/^.*(^|[^a-z])fn /, \"\", s) }' f
";
    let portable = "\
awk '{ sub(/^(.*[^a-z])?fn /, \"\", s) }' f
# grep -oP in a comment is prose
rate=$(awk 'match($0, /line-rate=\"[^\"]*\"/) { print substr($0, RSTART + 11, RLENGTH - 12); exit }' f.xml)
sed -i.bak 's/a/b/' f
sed -e 's/a/b/' -e 's/c/d/' f | tr ',' '\\n'
grep -E 'x|y' f
size=$(stat -c %s f)  # portable-ok: this line runs only on Linux
keys=\"$(printf '%s\\n' \"${LIST[@]}\" | paste -sd'|' -)\"
run_scanner v -v allow=\"$keys\" -f - f
awk -v e='a\\nb' 'BEGIN { print e }'
joined=\"$(printf '%s\\n' \"${LIST[@]}\" |
    paste -sd, -)\"
awk -v z=\"$joined\" 1
j2=\"$(printf '%s\\n' \"${LIST[@]}\" \\
    | paste -sd, -)\"
awk -vw=\"$j2\" 1
k4=\"$(printf '%s\\n' a b | # it's a list
    paste -sd, -)\"
awk -v k=\"$k4\" 1
\"$BASH\" \"$SCRIPT_DIR/x.sh\"
exec \"$BASH\" .claude/scripts/x.sh
bash -c 'echo hi'
";
    let roots = [
        ".claude/scripts/demo.sh",
        "scripts/demo.sh",
        "packaging/demo.sh",
        ".github/actions/demo/run.sh",
    ];
    let mut files: Vec<(&str, &str)> = roots.iter().map(|r| (*r, gnu)).collect();
    files.push(("Taskfile.yml", gnu));
    files.push((".claude/scripts/clean.sh", portable));
    let dir = prose_tree(&files);
    let (code, out) = run_audit("audit-script-portability.sh", dir.path());
    assert_eq!(code, 1, "{out}");
    for root in roots.iter().chain(std::iter::once(&"Taskfile.yml")) {
        for line in 1..=8 {
            assert!(
                out.contains(&format!("{root}:{line}: ")),
                "{root}:{line} must be reported:\n{out}"
            );
        }
    }
    // A newline in an awk `-v` value: a list a variable holds one per line
    // (with the name attached to `-v` too), a value written across lines and
    // a `$'…\n…'` value. The assignment line itself is not reported, and a
    // list joined on a `|`- or `\`-continued line (in `portable`) is joined.
    for root in roots.iter().chain(std::iter::once(&"Taskfile.yml")) {
        for line in [10, 11, 14, 15] {
            assert!(
                out.contains(&format!("{root}:{line}: an awk -v value")),
                "{root}:{line} must be reported:\n{out}"
            );
        }
        for line in [9, 12, 13] {
            assert!(
                !out.contains(&format!("{root}:{line}: ")),
                "{root}:{line} must not be reported:\n{out}"
            );
        }
    }
    // bash or sh running a script takes the bash on PATH; a Taskfile line
    // runs under go-task's own shell and is not read for it.
    for root in &roots {
        for line in [16, 17] {
            assert!(
                out.contains(&format!("{root}:{line}: bash or sh running a script")),
                "{root}:{line} must be reported:\n{out}"
            );
        }
    }
    for line in [16, 17] {
        assert!(
            !out.contains(&format!("Taskfile.yml:{line}: ")),
            "Taskfile.yml:{line} must not be reported:\n{out}"
        );
    }
    // A `^` inside a group after a leading `^`, which BSD awk never matches.
    for root in roots.iter().chain(std::iter::once(&"Taskfile.yml")) {
        assert!(
            out.contains(&format!("{root}:18: a ^ anchor in a group")),
            "{root}:18 must be reported:\n{out}"
        );
    }
    assert!(!out.contains("clean.sh"), "{out}");

    let dir = prose_tree(&[
        (".claude/scripts/clean.sh", portable),
        ("Taskfile.yml", "version: '3'\n"),
    ]);
    let (code, out) = run_audit("audit-script-portability.sh", dir.path());
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("2 scripts read"), "{out}");
}

/// The bash the scanners run under. Every scanner asserts the 4.4 minimum
/// (`.claude/scripts/lib/require-bash.sh`), and macOS ships 3.2 at `/bin/bash`,
/// so a Homebrew bash is preferred wherever one is installed; elsewhere `PATH`
/// answers.
fn bash() -> Command {
    let homebrew = ["/opt/homebrew/bin/bash", "/usr/local/bin/bash"]
        .into_iter()
        .find(|candidate| Path::new(candidate).is_file());
    Command::new(homebrew.unwrap_or("bash"))
}

/// The awk the lexer agreement tests run the shared libraries under: gawk
/// from Homebrew where it is installed (macOS ships BSD awk), else `PATH`.
fn awk() -> Command {
    let gawk = [
        "/opt/homebrew/opt/gawk/libexec/gnubin/awk",
        "/usr/local/opt/gawk/libexec/gnubin/awk",
    ]
    .into_iter()
    .find(|candidate| Path::new(candidate).is_file());
    Command::new(gawk.unwrap_or("awk"))
}

fn run_audit(script: &str, root: &Path) -> (i32, String) {
    run_audit_with_path(script, root, None)
}

/// `shim`, when given, is prepended to `PATH` so a stubbed tool shadows the
/// real one.
fn run_audit_with_path(script: &str, root: &Path, shim: Option<&Path>) -> (i32, String) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(".claude/scripts")
        .join(script);
    let mut command = bash();
    command.arg(&path).arg(root);
    if let Some(shim) = shim {
        let inherited = std::env::var("PATH").unwrap_or_default();
        command.env("PATH", format!("{}:{inherited}", shim.display()));
    }
    let out = command
        .output()
        .unwrap_or_else(|e| panic!("running {}: {e}", path.display()));
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.code().unwrap_or(-1), text)
}

/// Every scanner prints its findings as `<crate-relative path>:<line>…`; the
/// rest of the output is the shared remediation prose.
fn hits(output: &str) -> Vec<String> {
    let mut found: Vec<String> = output
        .lines()
        .filter(|l| l.starts_with("crates/") && l.contains(".rs:"))
        .map(str::to_string)
        .collect();
    found.sort();
    found
}

fn at(src: &str, needle: &str) -> (usize, String) {
    let (index, line) = src
        .lines()
        .enumerate()
        .find(|(_, l)| l.contains(needle))
        .unwrap_or_else(|| panic!("the fixture no longer contains `{needle}`"));
    (index + 1, line.trim().to_string())
}

#[test]
fn binary_name_audit_reads_production_after_an_inline_test_module() {
    let dir = fixture_tree();
    let (code, out) = run_audit("audit-binary-name.sh", dir.path());

    let (line, text) = at(LIB_RS, "let production_binary");
    assert_eq!(
        hits(&out),
        vec![format!(
            "crates/demo/src/lib.rs:{line} (fn after_the_inline_module): {text}"
        )],
        "{out}"
    );
    assert_eq!(code, 1, "{out}");
}

#[test]
fn tag_family_audit_reads_production_after_an_inline_test_module() {
    let dir = fixture_tree();
    let (code, out) = run_audit("audit-tag-family.sh", dir.path());

    let (line, text) = at(LIB_RS, "let _production_family");
    let (forged_line, forged_text) = at(LIB_RS, "tag-family-ok: fake");
    assert_eq!(
        hits(&out),
        vec![
            format!("crates/demo/src/lib.rs:{line} (fn after_the_inline_module): {text}"),
            format!("crates/demo/src/lib.rs:{forged_line} (fn forged_tag_family): {forged_text}"),
        ],
        "{out}"
    );
    assert_eq!(code, 1, "{out}");
}

#[test]
fn test_isolation_audit_reports_test_code_only() {
    let dir = fixture_tree();
    let (code, out) = run_audit("audit-test-isolation.sh", dir.path());

    let (inline_line, inline_text) = at(LIB_RS, "INLINE_ONLY");
    let (sibling_line, sibling_text) = at(TESTS_RS, "SIBLING_FILE");
    let (hand_line, hand_text) = at(TESTS_RS, "SIBLING_JUSTIFIED");
    let (named_line, named_text) = at(NAMED_TESTS_RS, "NAMED_SIBLING_FILE");
    let (file_line, file_text) = at(INTEGRATION_RS, "INTEGRATION_FILE");
    let (env_forge_line, env_forge_text) = at(TESTS_RS, "env-ok: fake");
    let (cwd_forge_line, cwd_forge_text) = at(TESTS_RS, "cwd-ok: fake");
    assert_eq!(
        hits(&out),
        vec![
            format!("crates/demo/src/lib.rs:{inline_line}: [env] {inline_text}"),
            format!("crates/demo/src/named_tests.rs:{named_line}: [env] {named_text}"),
            format!("crates/demo/src/tests.rs:{hand_line}: [env-guard] {hand_text}"),
            format!("crates/demo/src/tests.rs:{env_forge_line}: [env] {env_forge_text}"),
            format!("crates/demo/src/tests.rs:{cwd_forge_line}: [cwd] {cwd_forge_text}"),
            format!("crates/demo/src/tests.rs:{sibling_line}: [env] {sibling_text}"),
            format!("crates/demo/tests/spawn.rs:{file_line}: [env] {file_text}"),
        ],
        "{out}"
    );
    assert_eq!(code, 1, "{out}");
}

/// A marker justifies the RACE; it does not justify a restore written out by
/// hand, which a failing assertion between the two halves skips outright,
/// leaking the override into the next test in the process. So a marked
/// mutation is reported `[env-guard]` unless its function names `EnvGuard` —
/// the fixture's `sibling_env_guard`, whose raw call IS the guard's own body.
/// The distinction is what makes the class rule enforceable: it flags the
/// hand-paired shape without flagging the guard that replaces it.
#[test]
fn test_isolation_audit_demands_a_guard_behind_every_marked_env_mutation() {
    let dir = fixture_tree();
    let (_, out) = run_audit("audit-test-isolation.sh", dir.path());

    let (hand_line, _) = at(TESTS_RS, "SIBLING_JUSTIFIED");
    let (guarded_line, _) = at(TESTS_RS, "SIBLING_GUARDED");
    let reported: Vec<String> = hits(&out)
        .into_iter()
        .filter(|h| h.contains("[env-guard]"))
        .collect();
    assert_eq!(
        reported,
        vec![format!(
            "crates/demo/src/tests.rs:{hand_line}: [env-guard] unsafe {{ std::env::set_var(\"SIBLING_JUSTIFIED\", \"1\") }}; // env-ok: serialised by serial(sibling_env)"
        )],
        "only the hand-restored call is reported; line {guarded_line} binds a guard.\n{out}"
    );
}

/// The spawn rule reports a test-context `Command::new("git")` outside the
/// retry helper, and the fixture-config rule reports a test-context line
/// setting a key the helper's fixture config already carries. A production
/// `-c commit.gpgsign=true` and a justified `core.hooksPath` are not
/// findings; a marker spelled inside a string literal is.
#[test]
fn spawn_retry_audit_reports_test_context_only() {
    let dir = fixture_tree();
    let (code, out) = run_audit("audit-test-spawn-retry.sh", dir.path());

    let (inline_line, inline_text) = at(LIB_RS, r#"arg("status")"#);
    let (file_line, file_text) = at(INTEGRATION_RS, r#"arg("init")"#);
    let (forged_line, forged_text) = at(TESTS_RS, "spawn-retry-ok: fake");
    // git-config-ok: this names the fixture's own finding, it sets nothing
    let (hand_line, hand_text) = at(TESTS_RS, r#""commit.gpgsign", "false""#);
    let (forged_cfg_line, forged_cfg_text) = at(TESTS_RS, "git-config-ok: fake");
    assert_eq!(
        hits(&out),
        vec![
            format!("crates/demo/src/lib.rs:{inline_line}: {inline_text}"),
            format!("crates/demo/src/tests.rs:{forged_line}: {forged_text}"),
            format!("crates/demo/src/tests.rs:{hand_line}: [fixture-config] {hand_text}"),
            format!(
                "crates/demo/src/tests.rs:{forged_cfg_line}: [fixture-config] {forged_cfg_text}"
            ),
            format!("crates/demo/tests/spawn.rs:{file_line}: {file_text}"),
        ],
        "{out}"
    );
    assert_eq!(code, 1, "{out}");
}

/// `audit-test-exec-writer.sh` has to see EVERY spelling of an executable
/// mode — `PermissionsExt`'s `Permissions::from_mode(0o755)` argument and
/// `perms.set_mode(0o755)` mutation, and the `.mode(0o755)` builder call of
/// `OpenOptionsExt`/`DirBuilderExt` — because a call site picks any of them
/// freely and each one the audit could not see was a writer it waved through.
/// It must also stay off production chmods (a stage staging a real binary into
/// a package tree, a production `DirBuilder` mode) and off a mode carrying an
/// `exec-writer-ok:` marker. (Spelled without the comment slashes so this
/// sentence cannot arm the scanner's own marker rule.)
#[test]
fn exec_writer_audit_reports_every_mode_spelling_in_test_context_only() {
    let dir = fixture_tree();
    let (code, out) = run_audit("audit-test-exec-writer.sh", dir.path());

    let (set_mode_line, set_mode_text) = at(LIB_RS, "perms.set_mode");
    let (from_mode_line, from_mode_text) = at(TESTS_RS, r#""sibling-stub""#);
    let (builder_line, builder_text) = at(TESTS_RS, r#""opts-stub""#);
    let (forged_line, forged_text) = at(TESTS_RS, "exec-writer-ok: fake");
    assert_eq!(
        hits(&out),
        vec![
            format!("crates/demo/src/lib.rs:{set_mode_line}: {set_mode_text}"),
            format!("crates/demo/src/tests.rs:{from_mode_line}: {from_mode_text}"),
            format!("crates/demo/src/tests.rs:{builder_line}: {builder_text}"),
            format!("crates/demo/src/tests.rs:{forged_line}: {forged_text}"),
        ],
        "{out}"
    );
    assert_eq!(code, 1, "{out}");
}

/// The two audits that check nothing but a marker: `audit-log-status.sh`'s
/// `status-ok:` and `audit-repo-identity.sh`'s `slug-ok:` / `token-ok:`. Each
/// fixture pairs one genuine marker with one spelled inside a string literal;
/// only the forged one is a hit, because a marker is read from the comment
/// half of its line and a string literal is code.
#[test]
fn log_status_audit_reads_its_marker_from_the_comment_half() {
    let dir = fixture_tree();
    let (code, out) = run_audit("audit-log-status.sh", dir.path());

    let (forged_line, forged_text) = at(LIB_RS, "status-ok: fake");
    assert_eq!(
        hits(&out),
        vec![format!(
            "crates/demo/src/lib.rs:{forged_line}: {forged_text}"
        )],
        "{out}"
    );
    assert_eq!(code, 1, "{out}");
}

#[test]
fn repo_identity_audit_reads_its_markers_from_the_comment_half() {
    let dir = fixture_tree();
    let (code, out) = run_audit("audit-repo-identity.sh", dir.path());

    let (slug_line, slug_text) = at(LIB_RS, "slug-ok: fake");
    let (token_line, token_text) = at(LIB_RS, "token-ok: fake");
    assert_eq!(
        hits(&out),
        vec![
            format!("crates/demo/src/lib.rs:{slug_line}:    {slug_text}"),
            format!("crates/demo/src/lib.rs:{token_line}:    {token_text}"),
        ],
        "{out}"
    );
    assert_eq!(code, 1, "{out}");
}

/// The collector's fail-loud direction, the half a permissive edit would
/// silently reopen: grep's own failure is an error, so it cannot pass as an empty result. Both a grep
/// that ran and failed and a grep that is not there stop the audit at exit 2,
/// the code reserved for "the scan did not run".
#[test]
fn a_collection_whose_grep_fails_stops_the_audit() {
    for status in [2, 127] {
        let dir = fixture_tree();
        let shim = dir.path().join("shim");
        std::fs::create_dir_all(&shim).expect("shim dir");
        anodizer_core::test_helpers::fake_tool::write_executable_script(
            &shim.join("grep"),
            &format!("#!/bin/sh\nprintf 'grep: unusable\\n' >&2\nexit {status}\n"),
        );

        let (code, out) = run_audit_with_path("audit-log-status.sh", dir.path(), Some(&shim));
        assert_eq!(code, 2, "grep exiting {status} must stop the audit: {out}");
        assert!(
            out.contains(&format!(
                "file collection exited {status}; the scan did not run."
            )),
            "{out}"
        );
    }
}

/// Drive `lib/scan.sh`'s collector directly. `body` runs from `dir` with the
/// real helper sourced, and `stdin` is fed to it so a helper that leaves grep
/// reading the caller's stdin is visible as a wrong result or a hang.
fn run_collector(dir: &Path, body: &str, stdin: &str) -> (i32, String) {
    use std::io::Write;

    let lib = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(".claude/scripts/lib");
    let script = format!(
        "set -euo pipefail\nsource {}/require-bash.sh\nsource {}/scan.sh\n{body}\n",
        lib.display(),
        lib.display()
    );
    let mut child = bash()
        .arg("-c")
        .arg(&script)
        .current_dir(dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawning bash");
    // A collector that never reads stdin (a refused call, an absent root) can
    // exit before this write, and the write then fails with EPIPE. That is
    // the wanted outcome, so only another error is a harness failure.
    match child
        .stdin
        .take()
        .expect("stdin")
        .write_all(stdin.as_bytes())
    {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
        Err(e) => panic!("feeding stdin: {e}"),
    }
    let out = child.wait_with_output().expect("collector output");
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.code().unwrap_or(-1), text)
}

/// The collector's whole parse is the `--`: options reach grep verbatim, so an
/// option's argument may be detached (`--include '*.rs'`) without the helper
/// having to know which options take one. Classifying operands by shape
/// instead put the argument in the pattern slot and left grep with no file
/// operand at all.
#[test]
fn the_collector_reads_a_detached_option_argument_as_grep_does() {
    let dir = fixture_tree();
    let (code, out) = run_collector(
        dir.path(),
        "collect_files X -rl --include '*.rs' -- 'set_var' crates\nprintf 'n=%d\\n' \"${#X[@]}\"",
        "",
    );
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains("n=4"),
        "a detached option argument must reach grep as written: {out}"
    );
}

/// Without the separator the helper cannot tell an option's argument from the
/// pattern, and a guess produces an empty result from a grep that never ran.
#[test]
fn the_collector_refuses_a_call_without_the_separator() {
    let dir = fixture_tree();
    let (code, out) = run_collector(
        dir.path(),
        "collect_files X -rl 'set_var' crates\nprintf 'reached\\n'",
        "",
    );
    assert_eq!(code, 2, "{out}");
    assert!(out.contains("collect_files called without --"), "{out}");
    assert!(!out.contains("reached"), "the call must not return: {out}");
}

/// A collection with NO root at all still runs grep, which then has no file
/// operand; `< /dev/null` is what keeps it from reading the caller's stdin.
/// Spelled without `-r`, because a recursive grep with no operand reads the
/// working directory, skips stdin, and would prove nothing here.
#[test]
fn the_collector_never_reads_the_callers_stdin() {
    let dir = fixture_tree();
    let (code, out) = run_collector(
        dir.path(),
        "collect_files X -- 'set_var'\nprintf 'n=%d\\n' \"${#X[@]}\"",
        "set_var from stdin\n",
    );
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("n=0"), "stdin is not a scan root: {out}");
}

/// Every NAMED root absent is an empty result decided before grep runs, with no
/// grep over the whole tree. A different mechanism from the stdin guard above:
/// this call never reaches grep at all.
#[test]
fn a_collection_whose_every_named_root_is_absent_returns_empty() {
    let dir = fixture_tree();
    let (code, out) = run_collector(
        dir.path(),
        "collect_files X -r -- 'set_var' crates/*/absent\nprintf 'n=%d\\n' \"${#X[@]}\"",
        "set_var from stdin\n",
    );
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains("n=0"),
        "an absent named root scans nothing: {out}"
    );
}

/// A recursive collection that names no root at all is refused, naming the
/// flag. `grep -r` with no file operand recurses the working directory, so the
/// call would scan the whole tree — `target/` and vendored sources included —
/// and report the findings as violations of the audited rule.
#[test]
fn a_rootless_recursive_collection_is_refused_naming_the_flag() {
    let dir = fixture_tree();
    for flag in ["-r", "-R", "-rl", "--recursive", "--dereference-recursive"] {
        let (code, out) = run_collector(
            dir.path(),
            &format!("collect_files X {flag} -- 'set_var'\nprintf 'n=%d\\n' \"${{#X[@]}}\""),
            "",
        );
        assert_eq!(code, 2, "{flag} with no root must not run: {out}");
        assert!(
            out.contains(&format!("called with {flag} and no root")),
            "the refusal must name {flag}: {out}"
        );
    }
}

/// A NON-recursive rootless collection keeps working: it reaches grep with
/// stdin on /dev/null and returns empty, which is what the stdin guard checks.
#[test]
fn a_rootless_non_recursive_collection_is_still_allowed() {
    let dir = fixture_tree();
    let (code, out) = run_collector(
        dir.path(),
        "collect_files X --include='*.rs' -- 'set_var'\nprintf 'n=%d\\n' \"${#X[@]}\"",
        "set_var from stdin\n",
    );
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("n=0"), "{out}");
}

/// `collect_files` is handed OPTIONAL roots — `crates/*/src crates/*/tests` —
/// and a glob that matches nothing stays literal. An absent optional root is
/// not a failed scan: the roots that do exist are still read.
#[test]
fn an_absent_optional_scan_root_is_not_a_failed_scan() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("crates/demo/src/tests.rs");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("fixture dir");
    std::fs::write(&path, TESTS_RS).expect("fixture file");

    let (code, out) = run_audit("audit-test-isolation.sh", dir.path());
    assert_ne!(
        code, 2,
        "an absent crates/*/tests is not a scan failure: {out}"
    );
    assert!(!out.contains("the scan did not run"), "{out}");
    assert!(
        !hits(&out).is_empty(),
        "crates/*/src must still be scanned: {out}"
    );
}

/// Zero matches is a clean tree and the scan passes. The keyed-attribute
/// collection feeds a `sed | sort | wc` pipeline, and a bare grep at its head
/// aborts the whole audit under `pipefail` when nothing matches.
#[test]
fn a_tree_with_no_serial_attribute_reports_a_clean_scan() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("crates/demo/src/lib.rs");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("fixture dir");
    std::fs::write(&path, "pub fn f() -> u8 { 1 }\n").expect("fixture file");

    let (code, out) = run_audit("audit-serial-groups.sh", dir.path());
    assert_eq!(code, 0, "a tree with no #[serial] scans clean: {out}");
    assert!(
        out.contains("all 0 #[serial] attributes name a group (0 distinct groups)"),
        "{out}"
    );
}

const DEAD_PORT_TESTS_RS: &str = include_str!("fixtures/audit_scripts/dead_port_tests.rs.txt");

fn dead_port_tree(tests_rs: &str) -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("crates/demo/src/tests.rs");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("fixture dir");
    std::fs::write(&path, tests_rs).expect("fixture file");
    dir
}

/// A function that binds a listener only to learn its port is reported in
/// every spelling: an explicit `drop`, a block that ends, a helper returning
/// the port from a `let` broken across lines, and a temporary never bound to
/// a name. A listener that is accepted on, handed to a responder or served in
/// a loop is not, and neither is the spelling quoted in a string.
/// Every spelling of a listener bound for its port alone is a finding: an
/// explicit `drop`, a block that ends, a helper returning the port, the
/// address read off the bind expression (through `.await`, a parenthesised
/// bind argument, or a closure), a setter call or a `let _ =` standing in for
/// a use, and a second `let` of the same name ending the first listener. Not
/// a finding: a listener that accepts, one handed to a function or a struct,
/// one served as a temporary, a bind quoted in a string, and the one shape
/// that is not the race — a top-level listener that is never dropped, in a
/// test returning nothing.
#[test]
fn dead_port_audit_reports_every_listener_released_for_its_port() {
    let dir = dead_port_tree(DEAD_PORT_TESTS_RS);
    let (code, out) = run_audit("audit-test-dead-port.sh", dir.path());

    const NAMED: &str = "binds listener `listener` only to read its address";
    const CHAINED: &str = "reads the address of a listener it never keeps";
    let mut expected: Vec<String> = [
        ("a_dropped_listener_is_reported", NAMED),
        (
            "a_block_scoped_listener_is_reported",
            "binds listener `l` only to read its address",
        ),
        (
            "a_free_port_helper_is_reported",
            "binds listener `sock` only to read its address",
        ),
        ("a_temporary_listener_is_reported", CHAINED),
        ("a_parenthesised_bind_argument_is_reported", CHAINED),
        ("an_address_read_inside_a_closure_is_reported", CHAINED),
        ("a_setter_call_does_not_keep_the_listener", NAMED),
        ("a_let_underscore_does_not_keep_the_listener", NAMED),
        ("a_rebound_name_ends_the_first_listener", NAMED),
    ]
    .into_iter()
    .map(|(name, finding)| {
        let (line, _) = at(DEAD_PORT_TESTS_RS, &format!("fn {name}("));
        format!("crates/demo/src/tests.rs:{line}: fn {name} {finding}")
    })
    .collect();
    expected.sort();
    assert_eq!(hits(&out), expected, "{out}");
    assert_eq!(code, 1, "{out}");
}

#[test]
fn dead_port_audit_passes_once_the_tests_take_the_refusing_address() {
    let fixed: String = DEAD_PORT_TESTS_RS
        .split_inclusive("\n\n")
        .filter(|item| {
            !item.contains("_is_reported(")
                && !item.contains("does_not_keep_the_listener(")
                && !item.contains("ends_the_first_listener(")
        })
        .collect();
    let dir = dead_port_tree(&fixed);
    let (code, out) = run_audit("audit-test-dead-port.sh", dir.path());
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains("none of the 6 listener binds in test code is released for its port"),
        "{out}"
    );
}

/// `--count` tells the three classes apart, so the fixture checks what the
/// matcher matched and not only how much it read.
#[test]
fn the_dead_port_count_names_each_class_of_bind() {
    let dir = dead_port_tree(DEAD_PORT_TESTS_RS);
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(".claude/scripts/audit-test-dead-port.sh");
    let out = bash()
        .arg(&script)
        .arg("--count")
        .arg(dir.path())
        .output()
        .expect("running audit-test-dead-port.sh --count");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "named=12 chained=3 other=1"
    );
}

/// The audit reads the real tree's listener binds. The named count moves
/// with every responder test added, so it is held to a minimum: a spelling
/// change that empties the scan fails here and cannot print a clean scan
/// of nothing. The other two classes are checked exactly: a chained read is a
/// finding the clean scan above would have reported, and a bind the matcher
/// could place in neither class is a bind it did not read.
#[test]
fn the_dead_port_audit_reads_the_listener_binds_of_the_real_tree() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let script = repo.join(".claude/scripts/audit-test-dead-port.sh");
    let out = bash()
        .arg(&script)
        .arg("--count")
        .arg(&repo)
        .output()
        .expect("running audit-test-dead-port.sh --count");
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    let counts: std::collections::HashMap<&str, usize> = text
        .split_whitespace()
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k, v.parse().expect("a count")))
        .collect();
    assert!(counts["named"] >= 40, "the scan read {text}");
    assert_eq!(counts["chained"], 0, "{text}");
    assert_eq!(counts["other"], 0, "{text}");
}

const PATH_STUB_TESTS_RS: &str = include_str!("fixtures/audit_scripts/path_stub_tests.rs.txt");
const PATH_STUB_BINARY_SH: &str = include_str!("fixtures/audit_scripts/path_stub_binary.sh.txt");

fn path_stub_tree(tests_rs: &str) -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("crates/demo/src/tests.rs");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("fixture dir");
    std::fs::write(&path, tests_rs).expect("fixture file");
    // A PATH-swapping helper under core's test_helpers is called from every
    // crate's tests, so the fixture carries one the demo crate calls.
    let core = dir.path().join("crates/core/src/test_helpers/stubs.rs");
    std::fs::create_dir_all(core.parent().expect("parent")).expect("fixture dir");
    std::fs::write(&core, CORE_STUB_RS).expect("fixture file");
    dir
}

const CORE_STUB_RS: &str = "// path-stubs: none — the directory it puts first on PATH holds no tool\n\
    /// Puts a stub directory first on PATH, for every crate's tests.\n\
    pub fn core_stub() -> PathGuard {\n    EnvGuard::set(\"PATH\", \"/core-stub\")\n}\n";

/// The fixture with every finding answered: every fn gains `path_env` (a
/// key on a non-test fn is ignored by the scan), the test under another key
/// keeps it, the unresolvable key gets its reason and the orphan helper is
/// deleted.
fn path_stub_tests_all_keyed() -> String {
    PATH_STUB_TESTS_RS
        .replace("\nfn ", "\n#[serial_test::serial(path_env)]\nfn ")
        .replace("\nasync fn ", "\n#[serial_test::serial(path_env)]\nasync fn ")
        .replace("        fn $name()", "        #[serial_test::serial(path_env)]\n        fn $name()")
        .replace("#[serial(stub_counter)]", "#[serial(stub_counter, path_env)]")
        .replace(
            "fn an_unresolvable_name_is_reported_as_a_variable() {\n",
            "fn an_unresolvable_name_is_reported_as_a_variable() {\n    // not-path: the fixture's own counter\n",
        )
        .replace(
            "fn stub_nobody_calls() -> PathGuard {\n    FakeToolDir::new().activate()\n}",
            "fn stub_nobody_calls() -> PathGuard {\n    PathGuard::none()\n}",
        )
}

/// A test that swaps the process `PATH` is reported unless its serial
/// attribute names `path_env`. The mutators: no attribute, another key alone,
/// `file_serial` (a per-file lock), a test behind a multi-line attribute or a
/// block comment, `#[tokio::test]` / `#[rstest]` / `#[test_case]`, every
/// spelling of the swap (`EnvGuard::remove`, `set_var`, `remove_var`, an
/// aliased `set_var`, a multi-line `set_var`), the variable named through a
/// const or a same-fn `let`, a `macro_rules!` body, and a swap reached through
/// a helper, a helper's helper or a helper under core's `test_helpers/`. Not
/// reported: a second key BESIDE `path_env`, the key spelled over several
/// lines, another variable (literal or const) and the spelling quoted in a
/// string. A name the scan cannot resolve is a `[variable]` finding unless the
/// line above gives a reason, and a swapping helper no test calls is an
/// `[orphan]`.
#[test]
fn path_stub_serial_audit_reports_every_mutator_outside_the_group() {
    let dir = path_stub_tree(PATH_STUB_TESTS_RS);
    let (code, out) = run_audit("audit-path-stub-serial.sh", dir.path());

    let mut expected: Vec<String> = [
        "an_unkeyed_stub_test_is_reported",
        "a_stub_test_under_another_key_is_reported",
        "a_file_serial_key_is_reported",
        "a_test_behind_a_multi_line_attribute_is_reported",
        "a_test_behind_a_block_comment_is_reported",
        "an_async_test_is_reported",
        "an_rstest_test_is_reported",
        "a_test_case_test_is_reported",
        "an_aliased_set_var_is_reported",
        "a_const_naming_path_is_reported",
        "a_let_naming_path_is_reported",
        "$name",
        "a_test_swapping_through_a_helper_is_reported",
        "a_test_swapping_through_a_helper_of_a_helper_is_reported",
        "a_test_swapping_through_a_core_helper_is_reported",
    ]
    .into_iter()
    .map(|name| {
        let (line, _) = at(PATH_STUB_TESTS_RS, &format!("fn {name}("));
        format!(
            "crates/demo/src/tests.rs:{line}: [mutator] fn {name} swaps PATH without \
             #[serial(path_env)]"
        )
    })
    .collect();
    // A [variable] names the mutation's own line: that is where the marker goes.
    let (line, _) = at(PATH_STUB_TESTS_RS, "EnvGuard::set(key_from_elsewhere()");
    expected.push(format!(
        "crates/demo/src/tests.rs:{line}: [variable] fn \
         an_unresolvable_name_is_reported_as_a_variable names the variable it mutates \
         through a value the scan cannot resolve"
    ));
    let (line, _) = at(PATH_STUB_TESTS_RS, "fn stub_nobody_calls(");
    expected.push(format!(
        "crates/demo/src/tests.rs:{line}: [orphan] fn stub_nobody_calls swaps PATH and no \
         test calls it; if it is a test, its attribute was not read"
    ));
    expected.sort();
    let mut got = hits(&out);
    got.sort();
    assert_eq!(got, expected, "{out}");
    assert_eq!(code, 1, "{out}");
}

#[test]
fn path_stub_serial_audit_passes_a_tree_whose_mutators_are_all_keyed() {
    let dir = path_stub_tree(&path_stub_tests_all_keyed());
    let (code, out) = run_audit("audit-path-stub-serial.sh", dir.path());
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains(
            "all 18 PATH-swapping tests in 1 crate take #[serial(path_env)] (3 helpers derived)"
        ),
        "{out}"
    );
}

/// `--records` is what the reader audit takes as its one definition of a
/// mutator: the tests, the derived helpers (a core `test_helpers/` one as `*`),
/// the tools named in swapping fns and the file-level `path-stubs:` declaration.
#[test]
fn path_stub_serial_audit_records_name_every_mutator_and_stub() {
    let dir = path_stub_tree(PATH_STUB_TESTS_RS);
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(".claude/scripts/audit-path-stub-serial.sh");
    let out = bash()
        .arg(&script)
        .arg("--records")
        .arg(dir.path())
        .output()
        .expect("running audit-path-stub-serial.sh --records");
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    let mut kinds: Vec<&str> = text.lines().filter(|l| !l.starts_with("C ")).collect();
    kinds.sort();
    let (keyed, _) = at(PATH_STUB_TESTS_RS, "fn a_keyed_stub_test_is_not_reported(");
    assert!(
        kinds.contains(
            &format!("T demo crates/demo/src/tests.rs:{keyed} a_keyed_stub_test_is_not_reported 1")
                .as_str()
        ),
        "{text}"
    );
    for record in [
        "H * core_stub crates/core/src/test_helpers/stubs.rs:3",
        "H demo stub_absent crates/demo/src/tests.rs:",
        "H demo stub_absent_twice crates/demo/src/tests.rs:",
        "H demo stub_nobody_calls crates/demo/src/tests.rs:",
        "S demo faketool",
        "D demo crates/demo/src/tests.rs rawtool",
    ] {
        assert!(
            kinds.iter().any(|l| l.starts_with(record)),
            "{record} missing from\n{text}"
        );
    }
    assert_eq!(
        kinds.iter().filter(|l| l.starts_with("T ")).count(),
        18,
        "{text}"
    );
}

/// The population the mutator audit scans on the real tree, named one by one
/// so a spelling change that empties the scan fails here and cannot print a
/// clean scan of nothing. A crate joins this list the day its tests first
/// stub a tool on `PATH`.
#[test]
fn the_path_stub_audit_scans_every_crate_that_stubs_a_tool() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let script = repo.join(".claude/scripts/audit-path-stub-serial.sh");
    let out = bash()
        .arg(&script)
        .arg("--crates")
        .arg(&repo)
        .output()
        .expect("running audit-path-stub-serial.sh --crates");
    assert!(out.status.success(), "{out:?}");
    let crates: Vec<&str> = std::str::from_utf8(&out.stdout)
        .expect("utf8")
        .lines()
        .collect();
    assert_eq!(
        crates,
        [
            "cli",
            "core",
            "stage-blob",
            "stage-build",
            "stage-changelog",
            "stage-dmg",
            "stage-docker",
            "stage-makeself",
            "stage-notarize",
            "stage-nsis",
            "stage-publish",
            "stage-sign",
            "stage-snapcraft",
            "stage-srpm",
        ]
    );
}

/// Drive `audit-path-stub-readers.sh` over a fixture tree whose "test binary"
/// is a shell script answering libtest's `--list` and `--exact`.
fn run_path_stub_readers(root: &Path) -> (i32, String) {
    let binary = root.join("demo-tests");
    anodizer_core::test_helpers::fake_tool::write_executable_script(&binary, PATH_STUB_BINARY_SH);
    let binaries = root.join("binaries.txt");
    std::fs::write(&binaries, format!("demo {}\n", binary.display())).expect("binaries list");
    let out = path_stub_readers_with(root, &binaries);
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.code().unwrap_or(-1), text)
}

/// A reader is a test that spawns a tool its own binary stubs. Of the five
/// that do in the fixture, two are findings: the one spawning a `.tool()`
/// stub and the one spawning, under a cleared environment, the hand-built
/// stub the file's `path-stubs:` line declares. The keyed one and the one
/// carrying a reasoned marker are answered for, and a spawn made by another
/// tool is a note.
#[test]
fn path_stub_readers_audit_reports_the_unkeyed_readers_only() {
    let dir = path_stub_tree(PATH_STUB_TESTS_RS);
    let (code, out) = run_path_stub_readers(dir.path());

    let (stubbed, _) = at(PATH_STUB_TESTS_RS, "fn reads_the_stubbed_tool()");
    let (raw, _) = at(PATH_STUB_TESTS_RS, "fn reads_the_raw_tool()");
    assert_eq!(
        hits(&out),
        vec![
            format!(
                "crates/demo/src/tests.rs:{stubbed}: [reader] fn reads_the_stubbed_tool spawns \
                 faketool, which tests in this binary stub on PATH, without #[serial(path_env)]"
            ),
            format!(
                "crates/demo/src/tests.rs:{raw}: [reader] fn reads_the_raw_tool spawns rawtool, \
                 which tests in this binary stub on PATH, without #[serial(path_env)]"
            ),
        ],
        "{out}"
    );
    assert_eq!(code, 1, "{out}");
}

#[test]
fn path_stub_readers_audit_passes_once_the_readers_are_keyed() {
    let dir = path_stub_tree(&path_stub_tests_all_keyed());
    let (code, out) = run_path_stub_readers(dir.path());
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains("6 tests in 1 binary of 1 crate run alone"),
        "{out}"
    );
    assert!(
        out.contains(
            "note — 1 spawn of a stubbed tool was made by another tool, such as git signing commits."
        ),
        "{out}"
    );
}

fn path_stub_readers_with(root: &Path, binaries: &Path) -> std::process::Output {
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(".claude/scripts/audit-path-stub-readers.sh");
    bash()
        .arg(&script)
        .arg(root)
        .env("PATH_STUB_READERS_BINARIES", binaries)
        // The script works under the target directory of the tree it is
        // given; an inherited override would point it at the real one.
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .expect("running audit-path-stub-readers.sh")
}

fn assert_not_run(out: &std::process::Output, reason: &str) {
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("the scan did not run"), "{out:?}");
    assert!(err.contains(reason), "{out:?}");
}

/// A run that measured nothing is not a clean run: with no test binary to
/// drive, the audit stops at the code reserved for "the scan did not run".
#[test]
fn path_stub_readers_audit_refuses_to_pass_on_no_measurement() {
    let dir = path_stub_tree(PATH_STUB_TESTS_RS);
    let binaries = dir.path().join("binaries.txt");
    std::fs::write(&binaries, "").expect("empty binaries list");
    assert_not_run(
        &path_stub_readers_with(dir.path(), &binaries),
        "no test was run (0 binaries, 0 tests)",
    );
}

/// Every way the measurement can fail to happen is exit 2 with its reason,
/// so none of them prints a clean scan of nothing: a tree with no mutator, a mutator in an
/// integration test (a binary the audit does not build), a hand-built stub
/// its file does not declare, a test binary that is not executable, a
/// binary that cannot list its tests, a test that cannot be started, and a
/// tripwire record that cannot be read.
#[test]
fn path_stub_readers_audit_names_every_reason_it_could_not_measure() {
    let binary_list = |dir: &Path, line: &str| {
        let binaries = dir.join("binaries.txt");
        std::fs::write(&binaries, line).expect("binaries list");
        binaries
    };

    let dir = path_stub_tree("#[test]\nfn swaps_nothing() {}\n");
    std::fs::remove_file(dir.path().join("crates/core/src/test_helpers/stubs.rs")).expect("rm");
    let binaries = binary_list(dir.path(), "");
    assert_not_run(
        &path_stub_readers_with(dir.path(), &binaries),
        "no test swaps PATH",
    );

    let dir = path_stub_tree(PATH_STUB_TESTS_RS);
    let integration = dir.path().join("crates/demo/tests/stubbed.rs");
    std::fs::create_dir_all(integration.parent().expect("parent")).expect("dir");
    std::fs::write(
        &integration,
        "#[test]\nfn swaps_in_an_integration_test() {\n    let _p = FakeToolDir::new().activate();\n}\n",
    )
    .expect("fixture");
    let binaries = binary_list(dir.path(), "");
    let out = path_stub_readers_with(dir.path(), &binaries);
    assert_not_run(&out, "a PATH swap under crates/*/tests is not measured");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("crates/demo/tests/stubbed.rs"),
        "{out:?}"
    );

    let dir = path_stub_tree(&PATH_STUB_TESTS_RS.replacen("// path-stubs: rawtool", "//", 1));
    let binaries = binary_list(dir.path(), "");
    let out = path_stub_readers_with(dir.path(), &binaries);
    assert_not_run(&out, "does not say what it puts there");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("  crates/demo/src/tests.rs"),
        "{out:?}"
    );

    let dir = path_stub_tree(PATH_STUB_TESTS_RS);
    let missing = dir.path().join("no-such-binary");
    let binaries = binary_list(dir.path(), &format!("demo {}\n", missing.display()));
    assert_not_run(
        &path_stub_readers_with(dir.path(), &binaries),
        "is not executable",
    );

    let dir = path_stub_tree(PATH_STUB_TESTS_RS);
    let broken = dir.path().join("broken-tests");
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &broken,
        "#!/bin/sh\necho 'no listing' >&2\nexit 3\n",
    );
    let binaries = binary_list(dir.path(), &format!("demo {}\n", broken.display()));
    let out = path_stub_readers_with(dir.path(), &binaries);
    assert_not_run(&out, "could not list its tests");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("no listing"),
        "{out:?}"
    );

    let dir = path_stub_tree(PATH_STUB_TESTS_RS);
    let absent = dir.path().join("absent-tests");
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &absent,
        "#!/bin/sh\nif [ \"$1\" = --list ]; then echo 'tests::gone: test'; exit 0; fi\nexit 127\n",
    );
    let binaries = binary_list(dir.path(), &format!("demo {}\n", absent.display()));
    let out = path_stub_readers_with(dir.path(), &binaries);
    assert_not_run(&out, "a test could not be run");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("tests::gone exited 127"),
        "{out:?}"
    );

    // A tripwire record cat cannot read: a directory where a record belongs
    // makes cat fail even for root.
    let dir = path_stub_tree(PATH_STUB_TESTS_RS);
    let unreadable = dir.path().join("unreadable-tests");
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &unreadable,
        "#!/bin/sh\nif [ \"$1\" = --list ]; then echo 'tests::odd: test'; exit 0; fi\n\
         mkdir -p ../../target/path-stub-readers/pids/odd.hits\nexit 0\n",
    );
    let binaries = binary_list(dir.path(), &format!("demo {}\n", unreadable.display()));
    let out = path_stub_readers_with(dir.path(), &binaries);
    assert_not_run(&out, "cannot read the tripwire records in");
}

/// Every audit scanner runs on bash >= 4.4 — `mapfile` arrived in 4.0 and 4.4
/// is where `set -u` stopped treating an empty array's `"${arr[@]}"` as an
/// unset expansion — and the minimum is a property of the script SET as a
/// whole, independent of any feature list: a scanner that uses no array today grows one tomorrow, and a
/// detection rule keyed on today's spellings (`mapfile `, `[@]}"`, `readarray
/// -t` with index-only expansion) silently stops covering it. So every
/// `audit-*.sh` sources `lib/require-bash.sh`, and no script restates the
/// check inline.
#[test]
fn every_audit_script_sources_the_minimum_bash_check() {
    let mut scanned = 0usize;
    let mut missing = Vec::new();
    let mut restated = Vec::new();
    for script in audit_scripts() {
        let name = script
            .file_name()
            .expect("file name")
            .to_string_lossy()
            .into_owned();
        let body = std::fs::read_to_string(&script).expect("script body");
        scanned += 1;
        if !body.contains("source \"$LIB_DIR/require-bash.sh\"") {
            missing.push(name.clone());
        }
        if body.contains("BASH_VERSINFO") || body.contains("bash --version") {
            restated.push(name);
        }
    }
    assert!(
        missing.is_empty(),
        "every audit script sources lib/require-bash.sh; these do not: {missing:?}"
    );
    assert!(
        restated.is_empty(),
        "the minimum bash version is asserted once, in lib/require-bash.sh; these restate it: {restated:?}"
    );
    assert!(
        scanned >= 14,
        "expected every audit script to be scanned, found {scanned}"
    );
}

/// A scanner that could not run must never read as a clean scan. Every audit
/// script that loads an awk library from `.claude/scripts/lib` is driven from
/// a copy whose sibling `lib/` is empty, so awk dies loading its source: the
/// script has to fail with that error visible; an empty hit list with exit 0
/// fails the test.
#[test]
fn a_scanner_that_cannot_load_its_awk_library_fails_loudly() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let dir = TempDir::new().expect("temp dir");
    let lib = dir.path().join("lib");
    std::fs::create_dir(&lib).expect("lib dir");
    // Only the awk sources are withheld: the shared bash libraries still have
    // to load, or the scripts would die before ever reaching a scanner.
    for entry in std::fs::read_dir(repo.join(".claude/scripts/lib")).expect("lib dir") {
        let shared = entry.expect("lib entry").path();
        if shared.extension().is_some_and(|ext| ext == "sh") {
            let name = shared.file_name().expect("lib file name");
            std::fs::copy(&shared, lib.join(name))
                .unwrap_or_else(|e| panic!("copy {}: {e}", shared.display()));
        }
    }

    let mut checked = 0usize;
    for entry in std::fs::read_dir(repo.join(".claude/scripts")).expect("scripts dir") {
        let src = entry.expect("script entry").path();
        let name = src
            .file_name()
            .expect("file name")
            .to_string_lossy()
            .into_owned();
        if !name.starts_with("audit-") || !name.ends_with(".sh") {
            continue;
        }
        // `-f "$LIB_DIR/…"` is an awk source load; `source "$LIB_DIR/…"` is
        // the minimum bash check, which every script takes and no scanner depends on.
        if !std::fs::read_to_string(&src)
            .expect("script body")
            .contains("-f \"$LIB_DIR/")
        {
            continue;
        }
        checked += 1;
        let copy = dir.path().join(&name);
        std::fs::copy(&src, &copy).expect("copy the script beside an empty lib dir");
        let out = bash()
            .arg(&copy)
            .arg(&repo)
            .output()
            .unwrap_or_else(|e| panic!("running {name}: {e}"));
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(2),
            "{name} must exit 2 (\"the scan did not run\"), never 0 or the \
             violations-found 1.\n{stdout}{stderr}"
        );
        assert!(
            stderr.contains(".awk"),
            "{name} must leave the awk error visible, got: {stderr}"
        );
        assert!(
            stderr.contains("the scan did not run"),
            "{name} must say the scan did not run, got: {stderr}"
        );
    }
    assert!(
        checked >= 8,
        "expected every awk-library scanner to be driven, found {checked}"
    );
}

/// The premise behind `is_test_file`'s name match: every test source the
/// scanner names under `crates/*/src` — a `tests.rs` file, a `<name>_tests.rs`
/// file, and a whole `tests/` module directory, which matches no name rule of
/// its own and is claimed by its directory name — is declared `mod <stem>;`
/// under a test-only `cfg` by its parent module (`mod.rs`/`lib.rs`/`main.rs`
/// beside it, or the 2018-layout `<dir>.rs`), with the attribute on the item's
/// line or in the contiguous run of attribute and comment lines directly above
/// it. A path that matches by name but is compiled into production would be
/// skipped by the production-only scanners and reported by the test-only
/// ones — both wrong.
#[test]
fn every_named_test_source_is_declared_cfg_test() {
    let mut undeclared = Vec::new();
    let mut seen = 0usize;
    for src in anodizer_core::test_helpers::test_sources::workspace_crate_dirs()
        .into_iter()
        .map(|krate| krate.join("src"))
        .filter(|src| src.is_dir())
    {
        for file in test_sources(&src) {
            seen += 1;
            if let Err(why) = declared_under_test_cfg(&file) {
                undeclared.push(why);
            }
        }
    }
    assert!(seen > 0, "no name-matched test file in the workspace");
    assert!(
        undeclared.is_empty(),
        "name-matched test files not declared `#[cfg(test)] mod …;` by their parent: {undeclared:?}"
    );
}

/// The awk lexer's `is_test_file` and the Rust `is_test_source_path` answer
/// the same question for two families of consumer — the shell scanners and
/// the crates' structural scans. Feed both the same paths and compare
/// verdicts: a rule changed on one side alone fails here.
const AGREEMENT_PATHS: &[&str] = &[
    "crates/demo/src/tests.rs",
    "crates/demo/src/foo_tests.rs",
    "crates/demo/src/_tests.rs",
    "crates/demo/src/mytests.rs",
    "crates/demo/src/Foo_tests.rs",
    "crates/demo/src/tests.rs.bak",
    "crates/demo/src/lib.rs",
    "crates/demo/src/process/tests/mod.rs",
    "crates/demo/tests/integration.rs",
    "crates/demo/tests/nested/case.rs",
    "crates/tests/tests/case.rs",
    "src/tests/helper.rs",
    "tests.rs",
    "foo_tests.rs",
];

#[test]
fn test_source_predicate_agrees_with_the_awk_lexer() {
    let lib = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(".claude/scripts/lib");
    let dir = TempDir::new().expect("temp dir");
    let driver = dir.path().join("driver.awk");
    std::fs::write(&driver, "{ print (is_test_file($0) ? \"1\" : \"0\") }\n").expect("driver");
    let list = dir.path().join("paths.txt");
    std::fs::write(&list, format!("{}\n", AGREEMENT_PATHS.join("\n"))).expect("path list");

    let out = awk()
        .arg("-f")
        .arg(lib.join("rust-lex.awk"))
        .arg("-f")
        .arg(lib.join("test-regions.awk"))
        .arg("-f")
        .arg(&driver)
        .arg(&list)
        .output()
        .expect("running awk");
    assert!(
        out.status.success(),
        "awk failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let awk: Vec<&str> = std::str::from_utf8(&out.stdout)
        .expect("awk output is utf-8")
        .lines()
        .collect();
    assert_eq!(
        awk.len(),
        AGREEMENT_PATHS.len(),
        "awk answered {} of {} paths",
        awk.len(),
        AGREEMENT_PATHS.len()
    );
    let disagreements: Vec<String> = AGREEMENT_PATHS
        .iter()
        .zip(&awk)
        .map(|(path, verdict)| (path, *verdict == "1", is_test_source_path(Path::new(path))))
        .filter(|(_, awk_says, rust_says)| awk_says != rust_says)
        .map(|(path, awk_says, rust_says)| format!("{path}: awk={awk_says} rust={rust_says}"))
        .collect();
    assert!(
        disagreements.is_empty(),
        "is_test_file and is_test_source_path must agree: {disagreements:?}"
    );
}

/// The `cfg(…)` predicates whose test-only verdict both lexers must share.
/// Every accepted shape, every rejection the accepted ones are one token away
/// from, and the two non-attribute lines that must never be mistaken for a
/// gate.
const AGREEMENT_CFG_LINES: &[&str] = &[
    "#[cfg(test)]",
    "  #[cfg(test)] mod tests;",
    "#[cfg(all(test, unix))]",
    "#[cfg(all(test, not(windows)))]",
    "#[cfg(all(feature = \"x\", test))]",
    "#[cfg(all(all(test), unix))]",
    "#[cfg(any(test, feature = \"x\"))]",
    "#[cfg(all(any(test, unix), windows))]",
    "#[cfg(not(test))]",
    "#[cfg(not(all(test, unix)))]",
    "#[cfg(feature = \"testing\")]",
    "#[cfg(unix)]",
    "// gated by #[cfg(test)] somewhere else",
    "mod tests;",
];

/// The awk lexer's `is_test_only_cfg` and the Rust `is_test_only_cfg` decide
/// which `cfg(…)` predicates gate test code — the shell scanners bound their
/// test regions with one, the crates' structural scans check the premise
/// behind a name match with the other. A rule loosened on one side alone (an
/// `any(…)` counted as a gate, a `not(…)` term rejected beside a `test` one)
/// lets a production module be skipped as test code, or the reverse. Feed
/// both the same predicate lines and compare verdicts.
#[test]
fn test_only_cfg_predicate_agrees_with_the_awk_lexer() {
    let lib = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(".claude/scripts/lib");
    let dir = TempDir::new().expect("temp dir");
    let driver = dir.path().join("driver.awk");
    std::fs::write(
        &driver,
        "{ print (is_test_only_cfg($0) ? \"1\" : \"0\") }\n",
    )
    .expect("driver");
    let list = dir.path().join("cfg-lines.txt");
    std::fs::write(&list, format!("{}\n", AGREEMENT_CFG_LINES.join("\n"))).expect("cfg lines");

    let out = awk()
        .arg("-f")
        .arg(lib.join("rust-lex.awk"))
        .arg("-f")
        .arg(&driver)
        .arg(&list)
        .output()
        .expect("running awk");
    assert!(
        out.status.success(),
        "awk failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let awk: Vec<&str> = std::str::from_utf8(&out.stdout)
        .expect("awk output is utf-8")
        .lines()
        .collect();
    assert_eq!(
        awk.len(),
        AGREEMENT_CFG_LINES.len(),
        "awk answered {} of {} predicate lines",
        awk.len(),
        AGREEMENT_CFG_LINES.len()
    );
    let disagreements: Vec<String> = AGREEMENT_CFG_LINES
        .iter()
        .zip(&awk)
        .map(|(line, verdict)| (line, *verdict == "1", is_test_only_cfg(line)))
        .filter(|(_, awk_says, rust_says)| awk_says != rust_says)
        .map(|(line, awk_says, rust_says)| format!("{line}: awk={awk_says} rust={rust_says}"))
        .collect();
    assert!(
        disagreements.is_empty(),
        "the two `is_test_only_cfg` spellings must agree: {disagreements:?}"
    );
}

/// A Taskfile line with any trailing `#…` comment removed. Only ever applied
/// to key lines, whose value is empty, so no quoted `#` can be lost.
fn strip_trailing_comment(line: &str) -> &str {
    match line.split_once(" #") {
        Some((before, _)) => before.trim_end(),
        None => line.trim_end(),
    }
}

/// Whether `line` opens a top-level Taskfile target: two spaces of indent, a
/// name, and a colon that ends the line once any trailing comment is stripped
/// (`  doc:  # rustdoc` opens a target just as `  doc:` does).
fn is_top_level_key(line: &str) -> bool {
    if !line.starts_with("  ") || line.starts_with("   ") {
        return false;
    }
    if !line
        .chars()
        .nth(2)
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
    {
        return false;
    }
    strip_trailing_comment(line).ends_with(':')
}

/// The `cmds:` body of one top-level Taskfile target, or `None` when the file
/// declares no such target. The scan needs to tell a target that is absent
/// from one whose NAME it mis-parsed, so the fallible form is the primitive.
fn taskfile_block_opt(taskfile: &str, target: &str) -> Option<String> {
    let key = format!("  {target}:");
    let mut lines = taskfile
        .lines()
        .skip_while(|l| strip_trailing_comment(l) != key);
    let first = lines.next()?;
    let mut block = String::from(first);
    for line in lines {
        if is_top_level_key(line) {
            break;
        }
        block.push('\n');
        block.push_str(line);
    }
    Some(block)
}

/// The `cmds:` body of one top-level Taskfile target: from its key line to the
/// next top-level key.
fn taskfile_block(taskfile: &str, target: &str) -> String {
    taskfile_block_opt(taskfile, target)
        .unwrap_or_else(|| panic!("no `  {target}:` in Taskfile.yml"))
}

/// The targets one target block names: every `- task: <name>` item, plus
/// every entry of a `deps:` list in either spelling (`deps: [a, b]` and a
/// block list). A dep runs the target just as a cmd does, so a scan that
/// followed only `- task:` edges would miss half the graph.
fn child_tasks(block: &str) -> Vec<String> {
    let mut children = Vec::new();
    let mut in_deps = false;
    for line in block.lines() {
        let code = strip_trailing_comment(line);
        let trimmed = code.trim();
        // A key at the target's own field level closes any open deps list.
        if code.starts_with("    ") && !code.starts_with("     ") && trimmed.contains(':') {
            in_deps = false;
            if let Some(rest) = trimmed.strip_prefix("deps:") {
                let rest = rest.trim();
                match rest.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
                    Some(inline) => children.extend(
                        inline
                            .split(',')
                            .map(|n| n.trim().to_string())
                            .filter(|n| !n.is_empty()),
                    ),
                    None => in_deps = rest.is_empty(),
                }
                continue;
            }
        }
        if let Some(item) = trimmed.strip_prefix("- ") {
            let item = item.trim();
            match item.strip_prefix("task: ") {
                Some(name) => children.push(name.trim().to_string()),
                None if in_deps => children.push(item.to_string()),
                None => {}
            }
        }
    }
    children
}

/// Every target reachable from `roots` through `child_tasks`, roots included.
/// The `seen` guard is what makes this terminate: the graph is a DAG only by
/// convention, and a diamond would otherwise revisit a shared child.
fn reachable_tasks(taskfile: &str, roots: &[&str]) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    // Each queued child carries the parent whose block named it, so an edge
    // this parser did not understand can say where it came from.
    let mut queue: Vec<(String, Option<String>)> =
        roots.iter().map(|r| ((*r).to_string(), None)).collect();
    while let Some((name, parent)) = queue.pop() {
        if seen.contains(&name) {
            continue;
        }
        let block = match (taskfile_block_opt(taskfile, &name), &parent) {
            (Some(block), _) => block,
            // A child with no block is an edge whose text was mis-read. Reporting
            // it as a missing target sends the reader hunting
            // for a target nobody ever wrote. A root, named by the caller, is
            // the other case and keeps the plain lookup panic.
            (None, Some(parent)) => {
                panic!("`task {parent}` has a dep the scan cannot resolve: `{name}`")
            }
            (None, None) => taskfile_block(taskfile, &name),
        };
        for child in child_tasks(&block) {
            queue.push((child, Some(name.clone())));
        }
        seen.push(name);
    }
    seen.sort();
    seen
}

/// Whether a Taskfile target block runs `target`, by cmd or by dep. Matching
/// whole names is what keeps `docs:validate-readme` from reading as `doc`.
fn runs_task(block: &str, target: &str) -> bool {
    child_tasks(block).iter().any(|child| child == target)
}

/// A target key may carry a trailing comment. Ending a block only on a bare
/// `…:` would swallow the next target whole, and every "the rustdoc gate is
/// not in this block" assertion below would then read one block too wide and
/// pass on a tree where it is.
#[test]
fn a_taskfile_key_with_a_trailing_comment_ends_the_previous_block() {
    let snippet = "tasks:\n  first:\n    cmds:\n      - echo one\n  second:  # trailing\n    cmds:\n      - echo two\n";
    let first = taskfile_block(snippet, "first");
    assert!(
        first.contains("echo one") && !first.contains("echo two"),
        "the commented key must end the first block, got:\n{first}"
    );
    let second = taskfile_block(snippet, "second");
    assert!(
        second.contains("echo two"),
        "a commented key must still open its own block, got:\n{second}"
    );
}

/// The terminator inspects the third character of a line; a multi-byte one
/// (a `—` opening an indented comment) must not split it.
#[test]
fn a_multibyte_char_at_the_key_column_is_not_a_key() {
    assert!(!is_top_level_key("  — a dashed comment line"));
    assert!(is_top_level_key("  doc:"));
    assert!(is_top_level_key("  doc:  # rustdoc"));
    assert!(!is_top_level_key("      - task: doc"));
}

/// The `seen` guard collapses a diamond to one visit. Kept acyclic so that
/// losing the guard fails as a duplicated name and does not hang the run;
/// a named assertion is the failure a reader can act on.
#[test]
fn the_task_graph_scan_visits_a_diamond_once() {
    let snippet = "tasks:\n  a:\n    cmds:\n      - task: b\n      - task: c\n  b:\n    deps: [d]\n  c:\n    cmds:\n      - task: d\n  d:\n    cmds:\n      - echo leaf\n";
    let visited = reachable_tasks(snippet, &["a"]);
    assert_eq!(
        visited,
        vec!["a", "b", "c", "d"],
        "the shared child `d` is visited once in all"
    );
}

/// The same guard is the only thing that terminates a cycle. Taskfile graphs
/// are acyclic only by convention, so test the cycle too.
#[test]
fn the_task_graph_scan_terminates_on_a_cycle() {
    let snippet = "tasks:\n  a:\n    cmds:\n      - task: b\n  b:\n    cmds:\n      - task: a\n";
    assert_eq!(reachable_tasks(snippet, &["a"]), vec!["a", "b"]);
}

/// A dep spelling this parser does not understand yields a child name that
/// names no target. Saying "no such target" would describe a Taskfile bug that
/// does not exist; the bug is in the scan, so the message says so and names
/// the parent and the raw text.
#[test]
fn an_unparsed_dep_names_its_parent_and_its_raw_text() {
    let snippet = "tasks:\n  t:\n    deps: [{task: x}]\n    cmds:\n      - echo hi\n";
    let panic = std::panic::catch_unwind(|| reachable_tasks(snippet, &["t"]))
        .expect_err("an unparsed dep must fail the scan");
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or_default()
        .to_string();
    assert_eq!(
        message, "`task t` has a dep the scan cannot resolve: `{task: x}`",
        "the failure must name the scan's own gap"
    );
}

/// `deps:` runs a target as surely as `cmds:` does, in either spelling.
#[test]
fn a_dep_is_an_edge_in_both_spellings() {
    let inline = "tasks:\n  t:\n    deps: [one, two]\n    cmds:\n      - echo hi\n";
    assert_eq!(child_tasks(&taskfile_block(inline, "t")), ["one", "two"]);

    let block = "tasks:\n  t:\n    deps:\n      - one\n      - task: two\n    cmds:\n      - echo hi\n      - task: three\n";
    assert_eq!(
        child_tasks(&taskfile_block(block, "t")),
        ["one", "two", "three"]
    );

    // A bare `- item` outside a deps list is a shell command.
    let cmds_only = "tasks:\n  t:\n    cmds:\n      - cargo build\n";
    assert!(child_tasks(&taskfile_block(cmds_only, "t")).is_empty());

    // Whole names only: a longer sibling never reads as its prefix.
    let sibling = "tasks:\n  t:\n    cmds:\n      - task: docs:validate-readme\n";
    let block = taskfile_block(sibling, "t");
    assert!(!runs_task(&block, "doc"));
    assert!(runs_task(&block, "docs:validate-readme"));
}

/// Rustdoc over this workspace holds several GB, so it may not run on the
/// commit path; it is CI's job and `task gate`'s (and so `task push`'s). The
/// wiring spans four files that no compiler ties together — a rename or a
/// dropped line on one side leaves the gate silently ungated — so check all of
/// them textually, with no dependency on a `task` binary being installed.
#[test]
fn rustdoc_gate_is_wired_into_gate_and_ci_never_commit() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let taskfile = std::fs::read_to_string(repo.join("Taskfile.yml")).expect("Taskfile.yml");

    let doc = taskfile_block(&taskfile, "doc");
    assert!(
        doc.contains("_check:mem-headroom"),
        "the `doc:` target must refuse to start without memory headroom, got:\n{doc}"
    );
    assert!(
        doc.contains("cargo doc --workspace --no-deps --document-private-items"),
        "the `doc:` target must run the workspace rustdoc, got:\n{doc}"
    );

    // The minimum is only sound in two legs: an unreadable /proc/meminfo makes
    // the numeric comparison a shell error, which go-task would report with the
    // minimum's own message. Check the shape and leave the prose free.
    let headroom = taskfile_block(&taskfile, "_check:mem-headroom");
    let legs: Vec<&str> = headroom
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("- sh:"))
        .collect();
    assert_eq!(
        legs.len(),
        2,
        "the memory precondition is a digits guard followed by a minimum test, got:\n{headroom}"
    );
    assert!(
        legs[0].contains("^[0-9]+$"),
        "the first leg must reject a non-numeric MemAvailable reading, got: {}",
        legs[0]
    );
    assert!(
        legs[1].contains("-ge 8388608"),
        "the second leg must test the 8 GB minimum, got: {}",
        legs[1]
    );
    for leg in &legs {
        assert!(
            leg.contains("uname"),
            "every leg short-circuits off Linux, which alone publishes /proc/meminfo, got: {leg}"
        );
    }

    let gate = taskfile_block(&taskfile, "gate");
    assert!(
        runs_task(&gate, "doc"),
        "`task gate` must run the rustdoc gate, got:\n{gate}"
    );
    // Absent from `lint` alone proves nothing: `task commit` reaches the gate
    // through whatever it and `lint` chain, by cmd or by dep, so scan the whole
    // closure from the target a commit actually invokes.
    let commit_path = reachable_tasks(&taskfile, &["commit"]);
    for name in &commit_path {
        let block = taskfile_block(&taskfile, name);
        assert!(
            !runs_task(&block, "doc"),
            "`task {name}` is reachable from `task commit`, so it must not chain the rustdoc gate, got:\n{block}"
        );
    }
    assert_eq!(
        commit_path.len(),
        34,
        "the set of tasks `task commit` reaches changed; re-check that none of them runs the rustdoc gate and update the count: {commit_path:?}"
    );

    let ci = std::fs::read_to_string(repo.join(".github/workflows/ci.yml")).expect("ci.yml");
    assert!(
        ci.contains("\n  rustdoc:\n"),
        "ci.yml must carry a `rustdoc` job"
    );
    assert!(
        ci.contains("run: task doc"),
        "ci.yml's rustdoc job must run `task doc`"
    );

    let mirror = std::fs::read_to_string(repo.join(".claude/scripts/audit-gate-mirror.sh"))
        .expect("audit-gate-mirror.sh");
    assert!(
        mirror.contains(r#"[rustdoc]="doc""#),
        "the gate mirror must map ci.yml's rustdoc job to the local `doc` target"
    );
}

/// A directory holding an `awk` that reports a MemAvailable of 1024 kB and
/// delegates every other script to the real binary, so a scan of the task
/// graph runs against a host the 8 GB minimum rejects.
fn low_memory_awk_shim() -> tempfile::TempDir {
    let real = Command::new("sh")
        .args(["-c", "command -v awk"])
        .output()
        .expect("locating awk");
    let real = String::from_utf8_lossy(&real.stdout).trim().to_string();
    assert!(!real.is_empty(), "awk must be on PATH for this test");

    let dir = tempfile::tempdir().expect("shim dir");
    let shim = dir.path().join("awk");
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &shim,
        &format!(
            "#!/usr/bin/env bash\n\
             for a in \"$@\"; do\n\
             case \"$a\" in *MemAvailable*) echo 1024; exit 0 ;; esac\n\
             done\n\
             exec {real} \"$@\"\n"
        ),
    );
    dir
}

/// go-task evaluates `preconditions:` even under `-n`, so before the bypass
/// existed the gate-mirror audit exited 2 on a host under the memory minimum —
/// a question it never asked, answered by a resource it never spends.
#[test]
fn the_gate_mirror_audit_reads_the_graph_on_a_host_under_the_memory_minimum() {
    required_tool("task");
    required_tool("yq");
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let shim = low_memory_awk_shim();
    let (code, out) = run_audit_with_path("audit-gate-mirror.sh", &repo, Some(shim.path()));
    assert_eq!(
        code, 0,
        "a structural scan of the task graph spawns no rustdoc, so the memory \
         minimum must not decide it; got:\n{out}"
    );
}

/// The other direction: the bypass is scoped to the scan. A real `task gate`
/// on the same host still refuses, because that one would spawn rustdoc.
#[test]
#[cfg(target_os = "linux")]
fn the_memory_minimum_still_refuses_a_gate_run_on_a_host_under_it() {
    if Command::new("sh")
        .args(["-c", "command -v task >/dev/null"])
        .status()
        .map(|s| !s.success())
        .unwrap_or(true)
    {
        eprintln!(
            "SKIP the_memory_minimum_still_refuses_a_gate_run_on_a_host_under_it: task missing"
        );
        return;
    }
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let shim = low_memory_awk_shim();
    let inherited = std::env::var("PATH").unwrap_or_default();
    let out = Command::new("task")
        .args(["-n", "gate"])
        .current_dir(&repo)
        .env("PATH", format!("{}:{inherited}", shim.path().display()))
        .env_remove("ANODIZER_STRUCTURAL_WALK")
        .output()
        .expect("task -n gate");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !out.status.success() && text.contains("8388608 kB (8 GB)"),
        "without the scan's own bypass the memory minimum must still refuse; got:\n{text}"
    );
}

/// Every `audit-*.sh` under `.claude/scripts`.
fn audit_scripts() -> Vec<std::path::PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(".claude/scripts");
    let mut found: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
        .expect("scripts dir")
        .map(|e| e.expect("script entry").path())
        .filter(|p| {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            name.starts_with("audit-") && name.ends_with(".sh")
        })
        .collect();
    found.sort();
    found
}

/// How a wrapper runs the words after its options and operands.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Runs {
    /// The words are a command line: the next one is the command word.
    Command,
    /// The words are joined with spaces and run as one script (`watch`).
    Joined,
    /// Each word is a script of its own (`hyperfine`).
    EachScript,
    /// The words are the arguments of the user's shell (`su root -- -c
    /// 'cmd'`), read as a shell's arguments are; `-s`/`--shell` names that
    /// shell. A runuser `-u` puts it back to a command line.
    Shell,
}

/// A command that runs the command its remaining words name. The command
/// word is the first word after the wrapper's options, its `operands` (the
/// plain words it reads first, such as `timeout`'s duration) and any
/// `NAME=value` words. Matched on the basename, so `/usr/bin/env awk` peels
/// exactly as `env awk` does.
struct Wrapper {
    name: &'static str,
    /// Options whose value is the next word unless it is attached
    /// (`-uroot`, `--user=root`).
    valued: &'static [&'static str],
    /// Plain words read before the command.
    operands: usize,
    /// Options whose value is a command line the wrapper runs (`env -S`,
    /// `flock -c`), read as a script.
    scripts: &'static [&'static str],
    /// How the words after the options and operands run.
    runs: Runs,
}

impl Wrapper {
    const fn shell(self) -> Self {
        Wrapper {
            runs: Runs::Shell,
            ..self
        }
    }
}

const fn wrapper(
    name: &'static str,
    valued: &'static [&'static str],
    operands: usize,
    scripts: &'static [&'static str],
) -> Wrapper {
    Wrapper {
        name,
        valued,
        operands,
        scripts,
        runs: Runs::Command,
    }
}

/// Every wrapper the runner check peels, with the options of each (GNU, BSD,
/// util-linux, sudo and OpenBSD doas spellings, read from each tool's manual)
/// that take a value. This table is the source of truth; the rule file names
/// the wrappers only.
///
/// | Wrapper | Options with a value | Operands | Script option | Runs |
/// |---|---|---|---|---|
/// | `builtin`, `busybox`, `chronic`, `command`, `nohup`, `setsid`, `toybox`, `valgrind` | | | | command |
/// | `caffeinate` | `-t`, `-w` | | | command |
/// | `chroot` | `--groups`, `--userspec` | new root | | command |
/// | `chrt` | `-T`, `-P`, `-D` and long forms | priority | | command |
/// | `doas` | `-a`, `-u`, `-C` | | | command |
/// | `env` | `-a`, `-u`, `-C`, `-f`, `-P`, `-L`, `-U` and long forms; `-` is an option | | `-S`, `--split-string` | command |
/// | `exec` | `-a` | | | command |
/// | `flock` | `-w`, `-E` and long forms | lock file | `-c`, `--command` | command |
/// | `hyperfine` | `-w`, `-m`, `-M`, `-r`, `-P`, `-D`, `-L`, `-S`, `-n`, `-u` and long forms | | `-s`, `-p`, `-c`, `--conclude` and long forms | each word a script |
/// | `ionice` | `-c`, `-n`, `-p`, `-P`, `-u` and long forms | | | command |
/// | `ltrace` | `-a`, `-A`, `-D`, `-e`, `-F`, `-l`, `-n`, `-o`, `-p`, `-s`, `-u`, `-w`, `-x` and long forms | | | command |
/// | `nice` | `-n`, `--adjustment` | | | command |
/// | `nsenter` | `-t`, `-S`, `-G` and long forms | | | command |
/// | `perf` | `-e`, `-o`, `-p`, `-t`, `-r`, `-C`, `-G`, `-I`, `-x`, `-c`, `-F`, `-m` and long forms | subcommand | | command |
/// | `runuser` | `-u`, `-g`, `-G`, `-s`, `-w` and long forms (`-u` replaces the user operand) | user | `-c`, `--command`, `--session-command` | command |
/// | `script` | `-E`, `-I`, `-O`, `-B`, `-T`, `-m`, `-o`, `-t` and long forms | typescript file | `-c`, `--command` | command |
/// | `stdbuf` | `-i`, `-o`, `-e` and long forms | | | command |
/// | `strace` | `-a`, `-b`, `-e`, `-E`, `-I`, `-o`, `-O`, `-p`, `-P`, `-s`, `-S`, `-u`, `-U`, `-X` and long forms | | | command |
/// | `su` | `-g`, `-G`, `-s`, `-w` and long forms; `-` is an option | user | `-c`, `--command`, `--session-command` | command |
/// | `sudo` | `-a`, `-c`, `-u`, `-g`, `-C`, `-D`, `-p`, `-r`, `-t`, `-T`, `-U`, `-R`, `--host` and long forms | | | command |
/// | `taskset` | | mask or list | | command |
/// | `time` | `-f`, `-o` and long forms | | | command |
/// | `timeout` | `-s`, `-k` and long forms | duration | | command |
/// | `unshare` | `-S`, `-G`, `-R`, `-w`, `--propagation`, `--map-user`, `--map-group`, `--map-users`, `--map-groups`, `--monotonic`, `--boottime` and long forms | | | command |
/// | `watch` | `-n`, `-q` and long forms | | | joined into one script |
/// | `xargs` | `-a`, `-d`, `-E`, `-I`, `-J`, `-L`, `-n`, `-P`, `-R`, `-s`, `-S`, `--process-slot-var` and long forms | | | command |
///
/// An option whose value is optional and only ever attached (`xargs
/// --max-lines[=N]`, `unshare --mount[=file]`) is not listed: the next word
/// is never its value.
const WRAPPERS: &[Wrapper] = &[
    wrapper("builtin", &[], 0, &[]),
    wrapper("busybox", &[], 0, &[]),
    wrapper("caffeinate", &["-t", "-w"], 0, &[]),
    wrapper("chroot", &["--groups", "--userspec"], 1, &[]),
    wrapper("chronic", &[], 0, &[]),
    wrapper(
        "chrt",
        &[
            "-T",
            "-P",
            "-D",
            "--sched-runtime",
            "--sched-period",
            "--sched-deadline",
        ],
        1,
        &[],
    ),
    wrapper("command", &[], 0, &[]),
    wrapper("doas", &["-a", "-u", "-C"], 0, &[]),
    wrapper(
        "env",
        &[
            "-a", "--argv0", "-u", "--unset", "-C", "--chdir", "-f", "--file", "-P", "-L", "-U",
        ],
        0,
        &["-S", "--split-string"],
    ),
    wrapper("exec", &["-a"], 0, &[]),
    wrapper(
        "flock",
        &["-w", "--wait", "--timeout", "-E", "--conflict-exit-code"],
        1,
        &["-c", "--command"],
    ),
    Wrapper {
        runs: Runs::EachScript,
        ..wrapper(
            "hyperfine",
            &[
                "-w",
                "--warmup",
                "-m",
                "--min-runs",
                "-M",
                "--max-runs",
                "-r",
                "--runs",
                "-P",
                "--parameter-scan",
                "-D",
                "--parameter-step-size",
                "-L",
                "--parameter-list",
                "-S",
                "--shell",
                "-n",
                "--command-name",
                "-u",
                "--time-unit",
                "--style",
                "--sort",
                "--output",
                "--input",
                "--export-asciidoc",
                "--export-csv",
                "--export-json",
                "--export-markdown",
                "--export-orgmode",
            ],
            0,
            &[
                "-s",
                "--setup",
                "-p",
                "--prepare",
                "-c",
                "--cleanup",
                "--conclude",
            ],
        )
    },
    wrapper(
        "ionice",
        &[
            "-c",
            "--class",
            "-n",
            "--classdata",
            "-p",
            "--pid",
            "-P",
            "--pgid",
            "-u",
            "--uid",
        ],
        0,
        &[],
    ),
    wrapper(
        "ltrace",
        &[
            "-a",
            "--align",
            "-A",
            "-D",
            "-e",
            "-F",
            "-l",
            "--library",
            "-n",
            "--indent",
            "-o",
            "--output",
            "-p",
            "-s",
            "-u",
            "-w",
            "--where",
            "-x",
        ],
        0,
        &[],
    ),
    wrapper("nice", &["-n", "--adjustment"], 0, &[]),
    wrapper("nohup", &[], 0, &[]),
    wrapper(
        "nsenter",
        &["-t", "--target", "-S", "--setuid", "-G", "--setgroups"],
        0,
        &[],
    ),
    wrapper(
        "perf",
        &[
            "-e",
            "--event",
            "-o",
            "--output",
            "-p",
            "--pid",
            "-t",
            "--tid",
            "-r",
            "--repeat",
            "-C",
            "--cpu",
            "-G",
            "--cgroup",
            "-I",
            "--interval-print",
            "-x",
            "--field-separator",
            "-c",
            "--count",
            "-F",
            "--freq",
            "-m",
            "--mmap-pages",
            "--call-graph",
        ],
        1,
        &[],
    ),
    wrapper(
        "runuser",
        &[
            "-u",
            "--user",
            "-g",
            "--group",
            "-G",
            "--supp-group",
            "-s",
            "--shell",
            "-w",
            "--whitelist-environment",
        ],
        1,
        &["-c", "--command", "--session-command"],
    )
    .shell(),
    wrapper(
        "script",
        &[
            "-E",
            "--echo",
            "-I",
            "--log-in",
            "-O",
            "--log-out",
            "-B",
            "--log-io",
            "-T",
            "--log-timing",
            "-m",
            "--logging-format",
            "-o",
            "--output-limit",
            "-t",
        ],
        1,
        &["-c", "--command"],
    ),
    wrapper("setsid", &[], 0, &[]),
    wrapper(
        "stdbuf",
        &["-i", "--input", "-o", "--output", "-e", "--error"],
        0,
        &[],
    ),
    wrapper(
        "strace",
        &[
            "-a",
            "--columns",
            "-b",
            "--detach-on",
            "-e",
            "-E",
            "--env",
            "-I",
            "--interruptible",
            "-o",
            "--output",
            "-O",
            "--summary-syscall-overhead",
            "-p",
            "--attach",
            "-P",
            "--trace-path",
            "-s",
            "--string-limit",
            "-S",
            "--summary-sort-by",
            "-u",
            "--user",
            "-U",
            "--summary-columns",
            "-X",
            "--const-print-style",
        ],
        0,
        &[],
    ),
    wrapper(
        "su",
        &[
            "-g",
            "--group",
            "-G",
            "--supp-group",
            "-s",
            "--shell",
            "-w",
            "--whitelist-environment",
        ],
        1,
        &["-c", "--command", "--session-command"],
    )
    .shell(),
    wrapper(
        "sudo",
        &[
            "-a",
            "--auth-type",
            "-c",
            "--login-class",
            "-u",
            "--user",
            "-g",
            "--group",
            "-C",
            "--close-from",
            "-D",
            "--chdir",
            "--host",
            "-p",
            "--prompt",
            "-r",
            "--role",
            "-t",
            "--type",
            "-T",
            "--command-timeout",
            "-U",
            "--other-user",
            "-R",
            "--chroot",
        ],
        0,
        &[],
    ),
    wrapper("taskset", &[], 1, &[]),
    wrapper("time", &["-f", "--format", "-o", "--output"], 0, &[]),
    wrapper("timeout", &["-s", "--signal", "-k", "--kill-after"], 1, &[]),
    wrapper("toybox", &[], 0, &[]),
    wrapper(
        "unshare",
        &[
            "-S",
            "--setuid",
            "-G",
            "--setgroups",
            "-R",
            "--root",
            "-w",
            "--wd",
            "--propagation",
            "--map-user",
            "--map-group",
            "--map-users",
            "--map-groups",
            "--monotonic",
            "--boottime",
        ],
        0,
        &[],
    ),
    wrapper("valgrind", &[], 0, &[]),
    Wrapper {
        runs: Runs::Joined,
        ..wrapper("watch", &["-n", "--interval", "-q", "--equexit"], 0, &[])
    },
    wrapper(
        "xargs",
        &[
            "-a",
            "--arg-file",
            "-d",
            "--delimiter",
            "-E",
            "-I",
            "-J",
            "-L",
            "-n",
            "--max-args",
            "-P",
            "--max-procs",
            "-R",
            "-s",
            "--max-chars",
            "-S",
            "--process-slot-var",
        ],
        0,
        &[],
    ),
];

/// Wrappers that read a bare `-` as an option: `env -` clears the
/// environment, `su -` starts a login shell.
const DASH_OPTION: &[&str] = &["env", "su"];

/// A wrapper option whose value stands in for the wrapper's operands:
/// `runuser -u user cmd` names the user with `-u`, so the next plain word
/// is the command.
const OPERAND_OPTIONS: &[(&str, &str)] = &[("runuser", "-u"), ("runuser", "--user")];

/// Shells that run a script string given with `-c` (in any cluster: `-ec`,
/// `-lc`), or read their program from stdin with `-s` or no operand.
const SHELLS: &[&str] = &["bash", "sh", "dash", "zsh", "ksh", "mksh"];
/// A shell's long options that take the next word as their value.
const SHELL_VALUED_LONG: &[&str] = &["--rcfile", "--init-file"];

/// The text an expansion inside a script string is read as: a parameter
/// expansion, so one in command position is reported and one elsewhere is not.
const EXPANSION: &str = "$__expansion";

/// Builtins that answer whether a program EXISTS. The word after one is the
/// name being asked about; nothing runs it.
const PROBES: &[&str] = &["type", "hash", "which"];

/// `find` options whose argument is a whole command line, so a command
/// position opens after one.
const EXEC_OPTIONS: &[&str] = &["-exec", "-execdir", "-ok", "-okdir"];

/// Every basename that runs an awk program.
const AWK_NAMES: &[&str] = &["awk", "gawk", "mawk", "nawk"];

/// The shfmt release whose syntax tree the runner check reads: the
/// `version=` of setup-rust's `Install shfmt` step, the one place it is
/// written, which the CI test and coverage jobs install and the lockstep
/// audit compares with the shfmt on `PATH`.
fn shfmt_pin() -> String {
    let setup = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(".github/actions/setup-rust/action.yml");
    let setup = std::fs::read_to_string(setup).expect("setup-rust action");
    shfmt_step_version(&setup).expect("setup-rust's `Install shfmt` step sets `version=`")
}

/// Whether the pinned shfmt release is on `PATH`. Under `CI` a missing or
/// other release fails the test, so the CI shards cannot pass without the
/// check running; elsewhere the test skips with the same message.
fn shfmt_available() -> bool {
    let pin = shfmt_pin();
    let found = Command::new("shfmt")
        .arg("--version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    if found.as_deref() == Some(pin.as_str()) {
        return true;
    }
    let message = format!(
        "shfmt {pin} not on PATH (found {}); install it from \
         https://github.com/mvdan/sh/releases/tag/{pin}",
        found.as_deref().unwrap_or("none")
    );
    assert!(!anodizer_core::env_source::runs_under_ci(), "{message}");
    eprintln!("{message}; skipping");
    false
}

/// shfmt's syntax tree of the bash script `body`, or shfmt's message when it
/// cannot parse it.
fn shell_tree(body: &str) -> Result<serde_json::Value, String> {
    use std::io::Write as _;
    let mut child = Command::new("shfmt")
        .args(["-ln", "bash", "--to-json"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawning shfmt");
    child
        .stdin
        .take()
        .expect("shfmt stdin")
        .write_all(body.as_bytes())
        .expect("writing the script to shfmt");
    let out = child.wait_with_output().expect("waiting for shfmt");
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("shfmt's JSON: {e}"))
}

/// The source text a node spans.
fn source<'a>(body: &'a str, node: &serde_json::Value) -> &'a str {
    let at = |key: &str| node[key]["Offset"].as_u64().unwrap_or(0) as usize;
    body.get(at("Pos")..at("End")).unwrap_or("")
}

/// The characters of a shfmt word, each paired with whether quoting protects
/// it, with every quote and escape removed as bash removes them. An expansion
/// is written as `expansion`, or makes the whole word `None` when that is
/// `None`. `in_double`: the parts sit inside double quotes, where a backslash
/// escapes only `$`, `` ` ``, `"`, `\` and a newline.
fn word_chars(
    word: &serde_json::Value,
    in_double: bool,
    expansion: Option<&str>,
) -> Option<Vec<(char, bool)>> {
    let mut out = Vec::new();
    for part in word["Parts"].as_array().map_or(&[][..], Vec::as_slice) {
        match part["Type"].as_str()? {
            "Lit" => {
                let mut chars = part["Value"].as_str()?.chars();
                while let Some(c) = chars.next() {
                    if c != '\\' {
                        out.push((c, in_double));
                        continue;
                    }
                    match chars.next() {
                        Some(e) if !in_double || matches!(e, '$' | '`' | '"' | '\\' | '\n') => {
                            out.push((e, true));
                        }
                        Some(e) => out.extend([('\\', true), (e, true)]),
                        None => out.push(('\\', true)),
                    }
                }
            }
            "SglQuoted" if part["Dollar"] == true => {
                out.extend(ansi_c(part["Value"].as_str()?).chars().map(|c| (c, true)));
            }
            "SglQuoted" => out.extend(part["Value"].as_str()?.chars().map(|c| (c, true))),
            "DblQuoted" => out.extend(
                word_chars(part, true, expansion)?
                    .into_iter()
                    .map(|(c, _)| (c, true)),
            ),
            _ => out.extend(expansion?.chars().map(|c| (c, in_double))),
        }
    }
    Some(out)
}

/// The text bash makes of the body of a `$'…'` string: `$'a\x77k'` and
/// `$'a\167k'` are `awk`. Bash ends the word at a NUL (`$'awk\0zz'` is
/// `awk`), and keeps `\x`, `\u` and `\U` with no digit after them as written.
fn ansi_c(raw: &str) -> String {
    let mut out = String::new();
    let mut chars = raw.chars().peekable();
    // Up to `max` digits of base `radix`, as one character, or `None` when
    // no digit follows.
    let code = |chars: &mut std::iter::Peekable<std::str::Chars>, radix: u32, max: usize| {
        let mut value = 0u32;
        let mut digits = 0;
        for _ in 0..max {
            let Some(d) = chars.peek().and_then(|c| c.to_digit(radix)) else {
                break;
            };
            value = value * radix + d;
            digits += 1;
            chars.next();
        }
        (digits > 0).then(|| char::from_u32(value).unwrap_or('\u{fffd}'))
    };
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let Some(e) = chars.next() else {
            out.push('\\');
            break;
        };
        let decoded = match e {
            'a' => '\u{7}',
            'b' => '\u{8}',
            'e' | 'E' => '\u{1b}',
            'f' => '\u{c}',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'v' => '\u{b}',
            '0'..='7' => {
                let mut value = e.to_digit(8).unwrap_or(0);
                for _ in 0..2 {
                    let Some(d) = chars.peek().and_then(|c| c.to_digit(8)) else {
                        break;
                    };
                    value = value * 8 + d;
                    chars.next();
                }
                char::from_u32(value).unwrap_or('\u{fffd}')
            }
            'x' | 'u' | 'U' => {
                let max = match e {
                    'x' => 2,
                    'u' => 4,
                    _ => 8,
                };
                match code(&mut chars, 16, max) {
                    Some(c) => c,
                    None => {
                        out.push('\\');
                        e
                    }
                }
            }
            'c' => match chars.next() {
                Some(k) => char::from_u32(u32::from(k) & 0x1f).unwrap_or(k),
                None => {
                    out.push('\\');
                    'c'
                }
            },
            '\\' | '\'' | '"' | '?' => e,
            other => {
                out.push('\\');
                other
            }
        };
        if decoded == '\0' {
            break;
        }
        out.push(decoded);
    }
    out
}

/// The words bash's sequence expression `{x..y}` or `{x..y..step}` makes,
/// for single letters or integers, or `None` for any other brace text.
fn sequence(inner: &str) -> Option<Vec<String>> {
    let parts: Vec<&str> = inner.split("..").collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    let step = match parts.get(2) {
        Some(step) => step.parse::<i64>().ok()?.unsigned_abs().max(1),
        None => 1,
    };
    let (from, to) = (parts[0], parts[1]);
    let walk = |a: i64, b: i64| -> Vec<i64> {
        let n = a.abs_diff(b) / step;
        (0..=n)
            .map(|k| {
                if a <= b {
                    a + (k * step) as i64
                } else {
                    a - (k * step) as i64
                }
            })
            .collect()
    };
    if let (Ok(a), Ok(b)) = (from.parse::<i64>(), to.parse::<i64>()) {
        let padded = [from, to].iter().any(|t| {
            t.trim_start_matches('-').len() > 1 && t.trim_start_matches('-').starts_with('0')
        });
        let width = if padded { from.len().max(to.len()) } else { 0 };
        return Some(
            walk(a, b)
                .into_iter()
                .map(|v| format!("{v:0width$}"))
                .collect(),
        );
    }
    let letter = |t: &str| {
        let mut c = t.chars();
        c.next()
            .filter(|l| l.is_ascii_alphabetic() && c.next().is_none())
    };
    let (a, b) = (letter(from)?, letter(to)?);
    Some(
        walk(i64::from(a as u8), i64::from(b as u8))
            .into_iter()
            .map(|v| char::from(v as u8).to_string())
            .collect(),
    )
}

/// The text a word always has, or `None` when an expansion decides it.
/// Quoting and escapes are read through, so `'awk'`, `"awk"`, `a""wk` and
/// `a\wk` are `awk`.
fn static_word(word: &serde_json::Value) -> Option<String> {
    word_chars(word, false, None).map(|chars| chars.into_iter().map(|(c, _)| c).collect())
}

/// Every word bash's brace expansion makes of `chars`, in order: `{awk,}` is
/// `awk`, `x{a,b}` is `xa` and `xb`, `{a..c}` is `a`, `b` and `c`. Only an
/// unquoted `{…,…}` or `{x..y}` expands.
fn brace_expand(chars: Vec<(char, bool)>) -> Vec<Vec<(char, bool)>> {
    for (open, _) in chars
        .iter()
        .enumerate()
        .filter(|(_, c)| **c == ('{', false))
    {
        let (mut depth, mut cuts, mut close) = (0usize, vec![open], None);
        for (at, c) in chars.iter().enumerate().skip(open + 1) {
            match c {
                ('{', false) => depth += 1,
                ('}', false) if depth == 0 => {
                    close = Some(at);
                    break;
                }
                ('}', false) => depth -= 1,
                (',', false) if depth == 0 => cuts.push(at),
                _ => {}
            }
        }
        let Some(close) = close else {
            continue;
        };
        if cuts.len() == 1 && chars[open + 1..close].iter().all(|(_, quoted)| !quoted) {
            let inner: String = chars[open + 1..close].iter().map(|(c, _)| c).collect();
            let Some(items) = sequence(&inner) else {
                continue;
            };
            return items
                .into_iter()
                .flat_map(|item| {
                    let mut word = chars[..open].to_vec();
                    word.extend(item.chars().map(|c| (c, false)));
                    word.extend_from_slice(&chars[close + 1..]);
                    brace_expand(word)
                })
                .collect();
        }
        cuts.push(close);
        let words: Vec<_> = cuts
            .windows(2)
            .flat_map(|alt| {
                let mut word = chars[..open].to_vec();
                word.extend_from_slice(&chars[alt[0] + 1..alt[1]]);
                word.extend_from_slice(&chars[close + 1..]);
                brace_expand(word)
            })
            .collect();
        // Bash drops an unquoted word the expansion leaves empty.
        return words.into_iter().filter(|w| !w.is_empty()).collect();
    }
    vec![chars]
}

/// One word of a command line as the runner check reads it.
struct Word<'a> {
    /// The text the word always has, or `None` when an expansion decides it.
    text: Option<String>,
    /// The word as written, for the message.
    shown: &'a str,
    /// A `NAME=value` word, whatever its value.
    assignment: bool,
    /// The word's text with each expansion written as `EXPANSION`, for a
    /// word that is a script string.
    script: String,
}

/// The words of a call, after brace expansion.
fn words_of<'a>(body: &'a str, args: &[serde_json::Value]) -> Vec<Word<'a>> {
    let mut words = Vec::new();
    for arg in args {
        let shown = source(body, arg);
        let first = &arg["Parts"][0];
        let leads_with_name =
            first["Type"] == "Lit" && first["Value"].as_str().is_some_and(is_assignment);
        let script = word_chars(arg, false, Some(EXPANSION))
            .unwrap_or_default()
            .into_iter()
            .map(|(c, _)| c)
            .collect();
        let Some(chars) = word_chars(arg, false, None) else {
            words.push(Word {
                text: None,
                shown,
                assignment: leads_with_name,
                script,
            });
            continue;
        };
        for expanded in brace_expand(chars) {
            let text: String = expanded.into_iter().map(|(c, _)| c).collect();
            words.push(Word {
                assignment: leads_with_name || is_assignment(&text),
                script: text.clone(),
                text: Some(text),
                shown,
            });
        }
    }
    words
}

/// The suffix a reason found inside a script string carries.
const IN_SCRIPT: &str = ", in a script string";

/// Why the script string `script` may not run in an `audit-*.sh`, or `None`.
/// A string shfmt cannot parse is a reason of its own. A reason found in a
/// script string inside another carries the suffix once, with its depth.
fn forbidden_script(script: &str, substituted: bool) -> Option<String> {
    match shell_tree(script) {
        Err(message) => Some(format!(
            "a script string shfmt cannot parse (`{script}`): {message}"
        )),
        Ok(tree) => {
            let mut found = Vec::new();
            forbidden_in(script, &tree, substituted, 0, &mut found);
            found.sort();
            let (_, _, why) = found.into_iter().next()?;
            Some(nest_in_script(&why))
        }
    }
}

/// `why` with one more script string around it: `, in a script string` the
/// first time, then `, in a script string (depth N)`.
fn nest_in_script(why: &str) -> String {
    if let Some(inner) = why.strip_suffix(IN_SCRIPT) {
        return format!("{inner}{IN_SCRIPT} (depth 2)");
    }
    if let Some((inner, depth)) = why
        .strip_suffix(')')
        .and_then(|w| w.rsplit_once(&format!("{IN_SCRIPT} (depth ")))
        .and_then(|(inner, d)| d.parse::<u32>().ok().map(|d| (inner, d)))
    {
        return format!("{inner}{IN_SCRIPT} (depth {})", depth + 1);
    }
    format!("{why}{IN_SCRIPT}")
}

/// An option word split into its name and any value attached to it:
/// `--user=root` is `--user` and `root`. A cluster of short options
/// (`-it5`) is read up to the first one that takes a value, whose value is
/// the rest of the word.
fn split_option(option: &str, takes: impl Fn(&str) -> bool) -> (String, Option<&str>) {
    if option.starts_with("--") {
        return match option.split_once('=') {
            Some((name, value)) => (name.to_string(), Some(value)),
            None => (option.to_string(), None),
        };
    }
    let lead = &option[..1];
    for (at, c) in option.char_indices().skip(1) {
        let name = format!("{lead}{c}");
        if takes(&name) {
            let rest = &option[at + c.len_utf8()..];
            return (name, (!rest.is_empty()).then_some(rest));
        }
    }
    (option.to_string(), None)
}

/// What a command's standard input holds, from the statement's redirects.
enum Stdin {
    /// A heredoc or here-string: its text, expansions written as `EXPANSION`.
    Text(String),
    /// A file (`< file`), which the check does not read.
    File(String),
    /// The script's own stdin or a pipe.
    Inherited,
}

/// The standard input the redirects `redirs` of a statement in `body` give
/// its command: the last redirect of fd 0 wins.
fn stdin_of(body: &str, redirs: &[serde_json::Value]) -> Stdin {
    let mut stdin = Stdin::Inherited;
    for redir in redirs {
        if !redir["N"].is_null() && redir["N"]["Value"] != "0" {
            continue;
        }
        stdin = match redir["Op"].as_str().unwrap_or("") {
            "<<" | "<<-" => {
                let delimiter = &redir["Word"];
                let quoted = delimiter["Parts"].as_array().is_some_and(|parts| {
                    parts.iter().any(|p| {
                        p["Type"] != "Lit" || p["Value"].as_str().is_some_and(|v| v.contains('\\'))
                    })
                });
                let doc = &redir["Hdoc"];
                // A quoted delimiter leaves the body as written; an unquoted
                // one expands it as double quotes do.
                Stdin::Text(if quoted {
                    source(body, doc).to_string()
                } else {
                    word_chars(doc, true, Some(EXPANSION))
                        .unwrap_or_default()
                        .into_iter()
                        .map(|(c, _)| c)
                        .collect()
                })
            }
            "<<<" => Stdin::Text(
                word_chars(&redir["Word"], false, Some(EXPANSION))
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(c, _)| c)
                    .collect(),
            ),
            "<" | "<>" => Stdin::File(source(body, redir).to_string()),
            _ => continue,
        };
    }
    stdin
}

/// Why a shell reading its program from `stdin` may not run, or `None`.
fn forbidden_stdin(shell: &str, stdin: &Stdin, substituted: bool) -> Option<String> {
    match stdin {
        Stdin::Text(script) => forbidden_script(script, substituted),
        Stdin::File(redirect) => Some(format!(
            "a shell reading its program from a file the check does not read (`{shell} {redirect}`)"
        )),
        Stdin::Inherited => Some(format!(
            "a shell reading its program from stdin the check cannot read (`{shell}`)"
        )),
    }
}

/// Why the command line `words` (a call's words from its command position on)
/// may not stand in an `audit-*.sh`, or `None`. `NAME=value` words and the
/// wrappers above, with their options and operands, are peeled off first, so
/// `exec -a x /usr/bin/gawk -f x` answers for `gawk`. A shell's `-c` string,
/// the program a shell reads from `stdin`, a `trap` action and a wrapper's
/// script option are parsed and read as scripts. `eval` and a command word
/// an expansion decides are refused outright: an audit script has no
/// business with either, and both put a program the check cannot read into
/// command position. `"$BASH"`, the bash running the script, is read as
/// `bash`.
fn forbidden_words(words: &[Word], substituted: bool, stdin: &Stdin) -> Option<String> {
    forbidden_words_under(words, substituted, stdin, None)
}

/// [`forbidden_words`] for a command line that `appender` (`xargs`, `find
/// -exec`) runs with more words of its own appended, when there is one.
fn forbidden_words_under(
    words: &[Word],
    substituted: bool,
    stdin: &Stdin,
    mut appender: Option<&'static str>,
) -> Option<String> {
    let mut i = 0;
    // The wrapper being peeled, its operands still to read, whether its
    // words run as the user's shell's arguments, and whether `--` has
    // ended its options.
    let mut peeling: Option<(&Wrapper, usize, bool, bool)> = None;
    while let Some(word) = words.get(i) {
        i += 1;
        if word.assignment {
            continue;
        }
        if let Some((wrapper, operands, shell_args, ended)) = peeling.as_mut() {
            if !*ended && word.text.as_deref() == Some("--") {
                *ended = true;
                continue;
            }
            if let Some(option) = word.text.as_deref().filter(|t| {
                !*ended
                    && t.starts_with('-')
                    && (t.len() > 1 || DASH_OPTION.contains(&wrapper.name))
            }) {
                let takes =
                    |name: &str| wrapper.valued.contains(&name) || wrapper.scripts.contains(&name);
                let (name, attached) = split_option(option, takes);
                if !takes(&name) {
                    continue;
                }
                let value = match attached {
                    Some(value) => Some(value.to_string()),
                    None => {
                        i += 1;
                        words.get(i - 1).map(|w| w.script.clone())
                    }
                };
                if wrapper.scripts.contains(&name.as_str()) {
                    return value.and_then(|script| forbidden_script(&script, substituted));
                }
                // su's and runuser's `-s` names the program run as the
                // user's shell.
                if wrapper.runs == Runs::Shell && matches!(name.as_str(), "-s" | "--shell") {
                    let program = value.unwrap_or_default();
                    let base = program.rsplit('/').next().unwrap_or(&program);
                    if AWK_NAMES.contains(&base) {
                        return Some(format!("awk invoked directly (`{program}`, as the shell)"));
                    }
                }
                if OPERAND_OPTIONS.contains(&(wrapper.name, name.as_str())) {
                    *operands = 0;
                    *shell_args = false;
                }
                continue;
            }
            if *operands > 0 {
                *operands -= 1;
                continue;
            }
            if *shell_args {
                return forbidden_shell(wrapper.name, &words[i - 1..], substituted, stdin, None);
            }
            match wrapper.runs {
                Runs::Command | Runs::Shell => peeling = None,
                Runs::Joined => {
                    let script: Vec<&str> =
                        words[i - 1..].iter().map(|w| w.script.as_str()).collect();
                    return forbidden_script(&script.join(" "), substituted);
                }
                Runs::EachScript => {
                    return words[i - 1..]
                        .iter()
                        .find_map(|w| forbidden_script(&w.script, substituted));
                }
            }
        }
        if matches!(
            word.shown,
            "$BASH" | "\"$BASH\"" | "${BASH}" | "\"${BASH}\""
        ) {
            return forbidden_shell(word.shown, &words[i..], substituted, stdin, appender);
        }
        let Some(text) = word.text.as_deref() else {
            return Some(format!("a variable in command position (`{}`)", word.shown));
        };
        let base = text.rsplit('/').next().unwrap_or(text);
        if PROBES.contains(&base) || (base == "command" && command_only_prints(&words[i..])) {
            return None;
        }
        if text.is_empty() {
            continue;
        }
        if let Some(wrapper) = WRAPPERS.iter().find(|w| w.name == base) {
            if base == "xargs" {
                appender = Some("xargs");
            }
            peeling = Some((
                wrapper,
                wrapper.operands,
                wrapper.runs == Runs::Shell,
                false,
            ));
            continue;
        }
        if base == "eval" {
            return Some("eval".to_string());
        }
        if AWK_NAMES.contains(&base) {
            return Some(format!("awk invoked directly (`{}`)", word.shown));
        }
        if substituted && base == "grep" {
            return Some(format!(
                "a collection outside collect_files (`{}`)",
                word.shown
            ));
        }
        if SHELLS.contains(&base) {
            return forbidden_shell(word.shown, &words[i..], substituted, stdin, appender);
        }
        if base == "trap" {
            let action = words[i..].iter().find(|w| {
                !w.text
                    .as_deref()
                    .is_some_and(|t| t == "--" || (t.len() > 1 && t.starts_with('-')))
            })?;
            // `trap - SIG` resets the signal and runs nothing.
            return (action.text.as_deref() != Some("-"))
                .then(|| forbidden_script(&action.script, substituted))
                .flatten();
        }
        if base == "find" {
            // `find … -exec awk … {} +` runs awk as surely as a pipeline does.
            return words.iter().enumerate().skip(i).find_map(|(at, w)| {
                let opens = w.text.as_deref().is_some_and(|t| EXEC_OPTIONS.contains(&t));
                opens
                    .then(|| {
                        forbidden_words_under(
                            &words[at + 1..],
                            substituted,
                            &Stdin::Inherited,
                            Some("find -exec"),
                        )
                    })
                    .flatten()
            });
        }
        return None;
    }
    None
}

/// Whether `command`'s option words `args` hold `-v` or `-V` (alone or in a
/// cluster such as `-pv`), so it prints what the name is and runs nothing.
fn command_only_prints(args: &[Word]) -> bool {
    args.iter()
        .map_while(|w| {
            w.text
                .as_deref()
                .filter(|t| t.len() > 1 && t.starts_with('-') && *t != "--")
        })
        .any(|t| t.contains(['v', 'V']))
}

/// Why the shell `shell` with the arguments `args` may not run, or `None`.
/// A `-c` anywhere in a short cluster makes the first operand the script
/// string; each `o` or `O` in a cluster (`-euo pipefail`) and a long option
/// such as `--rcfile` take the next word; `--` ends the options. With `-s`,
/// or no operand at all, the shell reads its program from `stdin`; any other
/// first operand is a script file, which the check does not read. A word
/// that is nothing but a variable, among the options or as the first
/// operand, can hold `-c`, so it is refused. Under `appender`
/// (`xargs`, `find -exec`) a `-c` with no operand, or with `find`'s `{}`,
/// takes its script string from the words the appender adds.
fn forbidden_shell(
    shell: &str,
    args: &[Word],
    substituted: bool,
    stdin: &Stdin,
    appender: Option<&str>,
) -> Option<String> {
    let (mut runs_string, mut reads_stdin) = (false, false);
    let mut i = 0;
    while let Some(w) = args.get(i) {
        i += 1;
        // A word that is nothing but expansions can be any options; one
        // with text beside them (`"$DIR/x.sh"`) is the script operand.
        if w.text.is_none() && w.script.split(EXPANSION).all(str::is_empty) {
            return Some(format!(
                "shell options from a variable the check cannot read (`{shell} {}`)",
                w.shown
            ));
        }
        let text = w.text.as_deref().unwrap_or("");
        if text == "--" {
            break;
        }
        if text.len() < 2 || !(text.starts_with('-') || text.starts_with('+')) {
            i -= 1;
            break;
        }
        if text.starts_with("--") {
            i += usize::from(SHELL_VALUED_LONG.contains(&text));
            continue;
        }
        let letters = &text[1..];
        if text.starts_with('-') {
            runs_string |= letters.contains('c');
            reads_stdin |= letters.contains('s');
        }
        i += letters.chars().filter(|c| matches!(c, 'o' | 'O')).count();
    }
    let from_appender = || {
        appender.map(|appender| {
            format!(
                "a shell whose script string comes from the words {appender} appends, which the check cannot read (`{shell} -c`)"
            )
        })
    };
    match args.get(i) {
        Some(operand)
            if runs_string && appender.is_some() && operand.text.as_deref() == Some("{}") =>
        {
            from_appender()
        }
        Some(operand) if runs_string => forbidden_script(&operand.script, substituted),
        _ if runs_string => from_appender(),
        Some(_) if !reads_stdin => None,
        _ => forbidden_stdin(shell, stdin, substituted),
    }
}

/// Whether `word` is a `VAR=value` assignment, which precedes a command.
fn is_assignment(word: &str) -> bool {
    match word.find('=') {
        None | Some(0) => false,
        Some(split) => {
            let name = &word[..split];
            name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
    }
}

/// The command word of the first command `stmt` runs, through `{ … }` and
/// `( … )`, so `x || { true; }` is read as `x || true`.
fn leading_command(stmt: &serde_json::Value) -> Option<String> {
    let cmd = &stmt["Cmd"];
    match cmd["Type"].as_str()? {
        "CallExpr" => static_word(&cmd["Args"][0]),
        "Block" | "Subshell" => leading_command(cmd["Stmts"].get(0)?),
        _ => None,
    }
}

/// Every reason, with its line, a command in the syntax tree `node` may not
/// stand in an `audit-*.sh`. `substituted`: inside a `$(…)`, `<(…)`, `>(…)` or
/// backtick substitution, where a collection feeds a verdict without the
/// shared collector's status handling. `backquotes`: how many backtick
/// substitutions enclose the node. shfmt parses two levels; a third is left
/// as text holding a backtick in a word two levels in. One level in, a
/// backtick in a word is an escaped literal (`"a\\\`b"` prints a`b).
fn forbidden_in(
    body: &str,
    node: &serde_json::Value,
    substituted: bool,
    backquotes: u32,
    found: &mut Vec<(u64, usize, String)>,
) {
    let at = |node: &serde_json::Value| {
        (
            node["Pos"]["Line"].as_u64().unwrap_or(0),
            node["Pos"]["Offset"].as_u64().unwrap_or(0) as usize,
        )
    };
    match node {
        serde_json::Value::Array(items) => {
            for item in items {
                forbidden_in(body, item, substituted, backquotes, found);
            }
            return;
        }
        serde_json::Value::Object(_) => {}
        _ => return,
    }
    let (mut substituted, mut backquotes) = (substituted, backquotes);
    // A statement holds its command's redirects, so a call is read from the
    // statement around it: a shell's program can be its stdin.
    if node["Cmd"]["Type"] == "CallExpr" {
        let call = &node["Cmd"];
        let args = call["Args"].as_array().map_or(&[][..], Vec::as_slice);
        let redirs = node["Redirs"].as_array().map_or(&[][..], Vec::as_slice);
        if let Some(why) =
            forbidden_words(&words_of(body, args), substituted, &stdin_of(body, redirs))
        {
            let (line, offset) = at(call);
            found.push((line, offset, why));
        }
    }
    match node["Type"].as_str().unwrap_or("") {
        // A `true` or `:` after `||` swallows the failure before it.
        "BinaryCmd" if node["Op"] == "||" => {
            if let Some(word) = leading_command(&node["Y"])
                .filter(|w| matches!(w.rsplit('/').next(), Some("true" | ":")))
            {
                let (line, offset) = at(&node["Y"]);
                found.push((line, offset, format!("a swallowed failure (`|| {word}`)")));
            }
        }
        "CmdSubst" | "ProcSubst" => {
            substituted = true;
            backquotes += u32::from(node["Backquotes"] == true);
        }
        "Lit" if backquotes >= 2 && node["Value"].as_str().is_some_and(|v| v.contains('`')) => {
            let (line, offset) = at(node);
            found.push((
                line,
                offset,
                format!(
                    "a backtick substitution nested past what shfmt reads (`{}`)",
                    source(body, node)
                ),
            ));
        }
        _ => {}
    }
    if let serde_json::Value::Object(fields) = node {
        for (key, child) in fields {
            if !matches!(key.as_str(), "Pos" | "End") {
                forbidden_in(body, child, substituted, backquotes, found);
            }
        }
    }
}

/// Where each `# runner-ok: <why>` comment in the script `body` whose syntax
/// tree is `tree` sits: its line and offset when it trails a command, or the
/// next line and no offset when it stands on a line of its own. Only shfmt's
/// comment nodes are read, so the marker inside a quoted string or a script
/// string marks nothing.
fn runner_ok_lines(body: &str, tree: &serde_json::Value, marked: &mut Vec<(u64, Option<usize>)>) {
    match tree {
        serde_json::Value::Array(items) => {
            for item in items {
                runner_ok_lines(body, item, marked);
            }
        }
        serde_json::Value::Object(fields) => {
            for (key, child) in fields {
                if !matches!(key.as_str(), "Comments" | "Last") {
                    runner_ok_lines(body, child, marked);
                    continue;
                }
                for comment in child.as_array().map_or(&[][..], Vec::as_slice) {
                    let reason = comment["Text"]
                        .as_str()
                        .and_then(|t| t.trim_start().strip_prefix("runner-ok:"));
                    if !reason.is_some_and(|why| !why.trim().is_empty()) {
                        continue;
                    }
                    let line = comment["Hash"]["Line"].as_u64().unwrap_or(0);
                    let offset = comment["Hash"]["Offset"].as_u64().unwrap_or(0) as usize;
                    let before = body.get(..offset).unwrap_or("");
                    let own_line = before
                        .rsplit('\n')
                        .next()
                        .is_some_and(|lead| lead.trim().is_empty());
                    marked.push(if own_line {
                        (line + 1, None)
                    } else {
                        (line, Some(offset))
                    });
                }
            }
        }
        _ => {}
    }
}

/// Every reason, with its line, a command in the bash script `body` may not
/// stand in an `audit-*.sh`. A script shfmt cannot parse is one reason at
/// line 0 carrying shfmt's message: a script the check cannot read is not a
/// clean one. A variable in command position in the statement a `#
/// runner-ok: <why>` comment marks is the program the script exists to run,
/// and is not reported; no other reason can be marked. A trailing comment
/// marks the last command that starts before it on its line, and a comment
/// on a line of its own the first command of the next line, so one marker
/// never exempts two statements.
fn forbidden_commands(body: &str) -> Vec<(u64, String)> {
    let mut found = Vec::new();
    let mut marked = Vec::new();
    let mut calls = Vec::new();
    match shell_tree(body) {
        Ok(tree) => {
            forbidden_in(body, &tree, false, 0, &mut found);
            runner_ok_lines(body, &tree, &mut marked);
            call_starts(&tree, &mut calls);
        }
        Err(message) => found.push((0, 0, format!("shfmt cannot parse it: {message}"))),
    }
    let targets: Vec<usize> = marked
        .iter()
        .filter_map(|&(line, comment)| {
            let on_line = calls.iter().filter(|(l, _)| *l == line).map(|(_, o)| *o);
            match comment {
                Some(comment) => on_line.filter(|o| *o < comment).max(),
                None => on_line.min(),
            }
        })
        .collect();
    found.retain(|(_, offset, why)| {
        !(why.starts_with("a variable in command position") && targets.contains(offset))
    });
    found.sort();
    found
        .into_iter()
        .map(|(line, _, why)| (line, why))
        .collect()
}

/// The line and offset of every call in a shfmt tree.
fn call_starts(node: &serde_json::Value, calls: &mut Vec<(u64, usize)>) {
    match node {
        serde_json::Value::Array(items) => items.iter().for_each(|item| call_starts(item, calls)),
        serde_json::Value::Object(fields) => {
            if node["Type"] == "CallExpr" {
                calls.push((
                    node["Pos"]["Line"].as_u64().unwrap_or(0),
                    node["Pos"]["Offset"].as_u64().unwrap_or(0) as usize,
                ));
            }
            for (key, child) in fields {
                if !matches!(key.as_str(), "Pos" | "End") {
                    call_starts(child, calls);
                }
            }
        }
        _ => {}
    }
}

/// The first reason any command in `body` may not stand in an `audit-*.sh`.
fn forbidden_command(body: &str) -> Option<String> {
    forbidden_commands(body)
        .into_iter()
        .next()
        .map(|(_, why)| why)
}

/// A scan that could not run must not read as a clean scan, and two shared
/// helpers decide that: `lib/scan.sh`'s `run_scanner` captures awk's stdout,
/// leaves awk's stderr visible and exits 2 on any non-zero awk status, and its
/// `collect_files` does the same for the grep that feeds it. A bare
/// `var="$(awk …)"` under `set -e` instead exits 1 — the repo's
/// "violations found" code — with an empty findings block, and a
/// `grep … 2>/dev/null || true` collection hands the scanner an empty file
/// list, so a grep that never ran reads as a clean tree. The check reads
/// shfmt's syntax tree of each script, so a script added tomorrow with either
/// shape is caught before it ever runs, wherever in the script the command
/// sits.
#[test]
fn every_awk_invocation_goes_through_the_shared_runner() {
    if !shfmt_available() {
        return;
    }
    let mut forbidden = Vec::new();
    let mut scanners = 0usize;
    for script in audit_scripts() {
        let name = script.file_name().expect("file name").to_string_lossy();
        let body = std::fs::read_to_string(&script).expect("script body");
        for (line, why) in forbidden_commands(&body) {
            forbidden.push(format!("{name}:{line}: {why}"));
        }
        if body.contains("run_scanner ") || body.contains("collect_files ") {
            scanners += 1;
            assert!(
                body.contains("source \"$LIB_DIR/scan.sh\""),
                "{name} calls run_scanner/collect_files without sourcing lib/scan.sh"
            );
        }
        for (index, line) in logical_lines(&body) {
            if collect_without_separator(&line) {
                forbidden.push(format!(
                    "{name}:{index}: collect_files without a `--` separator: {}",
                    line.trim()
                ));
            }
        }
    }
    assert!(
        forbidden.is_empty(),
        "every awk program runs through lib/scan.sh's run_scanner and every collection through \
         collect_files; these do not: {forbidden:#?}"
    );
    assert!(
        scanners >= 15,
        "expected every scanning script to be scanned, found {scanners}"
    );
}

/// The `version=` its `Install shfmt` step sets, read from that step alone
/// so another tool's `version=` line elsewhere in the action is not taken
/// for it.
fn shfmt_step_version(action: &str) -> Option<String> {
    let step = action
        .split("\n    - name: ")
        .find(|s| s.starts_with("Install shfmt\n"))?;
    step.lines()
        .find_map(|l| l.trim().strip_prefix("version="))
        .map(str::to_string)
}

#[test]
fn the_shfmt_pin_is_read_from_the_shfmt_step_alone() {
    let action = |shfmt: &str, other: &str| {
        format!(
            "runs:\n  steps:\n    - name: Install nfpm\n      run: |\n        version={other}\n\n    \
             - name: Install shfmt\n      run: |\n        version={shfmt}\n\n    - name: Install coverage tools\n"
        )
    };
    assert_eq!(
        shfmt_step_version(&action("v3.14.1", "v2.0.0")).as_deref(),
        Some("v3.14.1")
    );
    assert_eq!(
        shfmt_step_version(&action("v3.13.0", "v3.14.1")).as_deref(),
        Some("v3.13.0")
    );
    assert_eq!(
        shfmt_step_version("runs:\n  steps:\n    - name: Other\n        version=v3.14.1\n"),
        None
    );
}

/// Whether `line` calls the shared collector without the `--` its option
/// parsing requires. The collector cannot tell an option's detached argument
/// from the pattern without one, so it refuses to guess.
fn collect_without_separator(line: &str) -> bool {
    line.contains("collect_files ") && !line.contains(" -- ")
}

/// The collector's `--` is the whole of its option parsing, so a call without
/// one is refused. Kept as its own table because the
/// separator rule is not part of `forbidden_command`: an accepted row there
/// once carried a call the collector would have exited 2 on.
#[test]
fn the_separator_rule_reads_both_spellings() {
    for line in [
        "collect_files FILES -rlE 'x' crates --include='*.rs'",
        "collect_files X -r 'set_var' crates",
    ] {
        assert!(collect_without_separator(line), "must be refused: {line}");
    }
    for line in [
        "collect_files FILES -rlE --include='*.rs' -- 'x' crates",
        "collect_files X -r -- 'set_var' crates/*/src",
        "run_scanner violations -f \"$LIB_DIR/rust-lex.awk\" -f - \"${FILES[@]}\"",
    ] {
        assert!(!collect_without_separator(line), "must be allowed: {line}");
    }
}

/// The script's lines with `\`-continuations joined, each paired with the
/// 1-based number of the line it starts on.
fn logical_lines(body: &str) -> Vec<(usize, String)> {
    let mut joined: Vec<(usize, String)> = Vec::new();
    let mut pending: Option<(usize, String)> = None;
    for (index, raw) in body.lines().enumerate() {
        let continued = raw.ends_with('\\');
        let piece = raw.strip_suffix('\\').unwrap_or(raw);
        match pending.as_mut() {
            Some((_, text)) => {
                text.push(' ');
                text.push_str(piece.trim_start());
            }
            None => pending = Some((index + 1, piece.to_string())),
        }
        if !continued {
            joined.push(pending.take().expect("a started line"));
        }
    }
    if let Some(last) = pending {
        joined.push(last);
    }
    joined
}

/// The spellings the runner check has to recognise: an awk, a `|| true`, a
/// collection in a substitution, `eval` or an expanded command word anywhere
/// bash runs a command, in a substitution inside arithmetic, a heredoc's
/// neighbour line, a function whose body is a subshell or a nested backtick
/// substitution. The allowed column is the other half of the same rule: an
/// `awk` in prose, a `.awk` path handed to `run_scanner`, a `grep`/`sed`
/// command line and text that is no command stay legal.
#[test]
fn the_runner_check_recognises_every_awk_spelling() {
    if !shfmt_available() {
        return;
    }
    for line in [
        "awk -f prog.awk file",
        "gawk -f prog.awk file",
        "mawk -f prog.awk file",
        "nawk -f prog.awk file",
        "command awk -f prog.awk file",
        "exec awk -f prog.awk file",
        "env awk -f prog.awk file",
        "env LC_ALL=C awk -f prog.awk file",
        "xargs awk -f prog.awk",
        "nice -n 5 awk -f prog.awk file",
        "/usr/bin/awk -f prog.awk file",
        "\\awk -f prog.awk file",
        "violations=\"$(awk -f prog.awk file)\"",
        "printf '%s' \"$x\" | awk -f prog.awk",
        "hits=$(cat file | /usr/local/bin/gawk '{ print }')",
        "$AWK -f prog.awk file",
        "${AWK} -f prog.awk file",
        "eval \"$program\"",
        "/usr/bin/env awk -f prog.awk file",
        "/usr/bin/env -S awk -f prog.awk file",
        "mapfile -t FILES < <(awk -f prog.awk file)",
        "readarray -t FILES < <(gawk -f prog.awk file)",
        "2>/dev/null awk -f prog.awk file",
        "2> /dev/null awk -f prog.awk file",
        "( awk -f prog.awk file )",
        "if [ -f x ]; then awk -f prog.awk x; fi",
        "for f in *; do awk -f prog.awk \"$f\"; done",
        "'awk' -f prog.awk file",
        "mapfile -t FILES < <(grep -rl x crates)",
        "files=\"$(grep -rl x crates)\"",
        "hits=\"$(sed -n 1p file)\" || true",
        "case \"$mode\" in\n    scan) awk -f prog.awk file ;;\nesac",
        "case \"$mode\" in\n    scan|run) gawk -f prog.awk file ;;\nesac",
        "case \"$mode\" in scan) awk -f prog.awk file ;; esac",
        "find crates -name '*.rs' -exec awk -f prog.awk {} +",
        "find crates -name '*.rs' -execdir mawk -f prog.awk {} \\;",
        "find crates -name '*.rs' -ok nawk -f prog.awk {} \\;",
        "find crates -name '*.rs' -okdir awk -f prog.awk {} \\;",
        "sed -n 1p file ||\ntrue",
        "coproc awk -f prog.awk file",
        "busybox awk -f prog.awk file",
        "toybox awk -f prog.awk file",
        "x=\"$(dirname \"$f\")\"; $AWK -f prog.awk file",
        "x=\"$(dirname \"$f\")\" || true",
        "[[ -n \"$(awk -f prog.awk file)\" ]]",
        "x=`awk -f prog.awk file`",
        "x=\"`awk -f prog.awk file`\"",
        "x=$(\n  cd d\n  awk -f prog.awk file\n)",
        "x=\"$(\n  cd d\n  awk -f prog.awk file\n)\"",
        "x=`\n  cd d\n  awk -f prog.awk file\n`",
        "(\n  cd d\n  awk -f prog.awk file\n)",
        "n=$(( $(awk -f p f) + 1 ))",
        "n=\"$(( $(awk -f p f) + 1 ))\"",
        "(( $(awk -f p f) > 0 ))",
        "n=$(( `awk -f p f` + 1 ))",
        "x=`echo \\`awk -f p f\\``",
        // A `<<` that opens no heredoc: a shift in arithmetic, quoted text.
        "x=$(( x << 2 ))\nawk -f p f",
        "(( x << 2 ))\nawk -f p f",
        "echo \"a << b\"\nawk -f p f",
        // A nested backtick inside double quotes, and one three levels deep.
        "x=`echo \"\\`awk -f p f\\`\"`",
        "x=`echo \\`echo \\\\\\`awk -f p f\\\\\\`\\``",
        // A function whose body is a subshell.
        "f() ( awk -f p f )",
        "f() { awk -f p f; }",
        "x || { true; }",
        // A no-op after `||`.
        "x || :",
        "x || { :; }",
        // A wrapper whose remaining words are a command, with its options.
        "timeout 5 awk 1",
        "timeout -k 5 -s KILL 10 awk 1",
        "nohup awk 1",
        "stdbuf -oL awk 1",
        "stdbuf -o L awk 1",
        "setsid awk 1",
        "env -u FOO awk 1",
        "env -C /tmp awk 1",
        "env -i PATH=/bin awk 1",
        "sudo -u root awk 1",
        "sudo -E -u root LC_ALL=C awk 1",
        "doas -u root awk 1",
        "xargs -I {} awk 1 {}",
        "xargs -0 -n 1 -P 4 gawk 1",
        "exec -a name awk 1",
        "builtin eval x",
        "chronic awk 1",
        "flock /tmp/l awk 1",
        "flock -w 5 /tmp/l awk 1",
        "ionice -c 3 awk 1",
        "chrt 10 awk 1",
        "taskset -c 0 awk 1",
        "caffeinate -i awk 1",
        "caffeinate -it 5 awk 1",
        "nice -n5 awk 1",
        "nice --adjustment=5 awk 1",
        "time -p awk 1",
        "\\time -p awk 1",
        // A script string a shell, `trap` or a wrapper option runs.
        "bash -c 'awk 1'",
        "sh -c \"awk 1\"",
        "bash -ec 'awk 1'",
        "bash -o pipefail -c 'awk 1'",
        "dash -c 'x || true'",
        "zsh -c 'eval x'",
        "x=$(sh -c 'grep -rl x crates')",
        "trap 'awk 1' EXIT",
        "trap -- 'awk 1' EXIT",
        "env -S 'awk -f p f'",
        "flock /tmp/l -c 'awk 1'",
        "xargs sh -c 'awk 1'",
        "find . -exec sh -c 'awk 1' \\;",
        "busybox sh -c 'awk 1'",
        "sh -c \"$script\"",
        "trap \"$cleanup\" EXIT",
        "bash -c 'if'",
        // Quoting and expansion bash removes before it runs the word.
        "a\"\"wk 1",
        "a\\wk 1",
        "{awk,} 1",
        "{awk,sort} 1",
        "{,}awk 1",
        // The marker exempts only a variable in command position, and only
        // with a reason.
        "awk 1 # runner-ok: not a variable",
        "\"$bin\" --list # runner-ok:",
        // The marker counts only as a comment: not inside a quoted string,
        // not inside a script string, and not trailing the command above.
        "echo '# runner-ok: x'; \"$AWK\" 1",
        "sh -c \"$AWK 1 # runner-ok: z\"",
        "x=1 # runner-ok: y\n\"$AWK\" 1",
        // A shell option cluster whose `o` takes the next word, and `--`
        // ending the options before the script string.
        "bash -euo pipefail -c 'awk 1'",
        "bash -eo pipefail -c 'awk 1'",
        "bash -c -- 'awk 1'",
        "sh -ec -- 'awk 1'",
        "sh -ec 'awk 1'",
        // A shell reading its program from stdin.
        "bash <<'EOF'\nawk 1\nEOF",
        "sh -s <<'EOF'\nawk 1\nEOF",
        "bash -s -- a b <<EOF\nawk 1\nEOF",
        "bash <<EOF\n$AWK 1\nEOF",
        "bash <<< 'awk 1'",
        "bash < file",
        "echo 'awk 1' | bash",
        // Value-taking options of each wrapper.
        "env -a name awk 1",
        "env --argv0 name awk 1",
        "env -f vars.env awk 1",
        "env - awk 1",
        "sudo -c class awk 1",
        "sudo -a type awk 1",
        "doas -a style awk 1",
        "xargs --process-slot-var X awk 1",
        "xargs --process-slot-var=X awk 1",
        // The other wrappers, with an option that takes a value where one does.
        "watch awk 1",
        "watch -n 2 'awk 1'",
        "chroot / awk 1",
        "chroot --userspec u:g / awk 1",
        "su -c 'awk 1'",
        "su - root -c 'awk 1'",
        "runuser -u x -- awk 1",
        "runuser root -c 'awk 1'",
        "script -qc 'awk 1' /dev/null",
        "script -q /dev/null awk 1",
        "unshare -r awk 1",
        "unshare -w /tmp awk 1",
        "nsenter -t 1 -m awk 1",
        "ionice -n 7 awk 1",
        "taskset 0x1 awk 1",
        "caffeinate -t 5 awk 1",
        "strace -e trace=open -- awk 1",
        "strace -o out awk 1",
        "ltrace -o out awk 1",
        "valgrind --tool=memcheck awk 1",
        "perf stat -e cycles awk 1",
        "hyperfine 'awk 1'",
        "hyperfine -w 3 'sort f' 'awk 1'",
        "hyperfine --setup 'awk 1' 'sort f'",
        // A sequence expression and ANSI-C quoting bash reads as awk.
        "{a..a}wk 1",
        "a{w..w}k 1",
        "$'a\\x77k' 1",
        "$'a\\167k' 1",
        "$'\\u0061wk' 1",
        // Bash ends an ANSI-C word at a NUL.
        "$'awk\\0' 1",
        "$'awk\\x00zz' 1",
        "$'awk\\c@x' 1",
        // su and runuser hand the words after the user to the user's shell,
        // and `-s` names that shell.
        "su root -- -o pipefail -c 'awk 1'",
        "su root -- -euo pipefail -c 'awk 1'",
        "runuser root -- -o pipefail -c 'awk 1'",
        "su -s /usr/bin/awk root",
        "runuser -s /usr/bin/awk root",
        "su --shell=/usr/bin/gawk root",
        // A shell's script string taken from what xargs or find appends.
        "printf 'awk 1\\0' | xargs -0 sh -c",
        "find . -print0 | xargs -0 bash -c",
        "find . -exec sh -c {} +",
        "find . -exec sh -c {} \\;",
        // Shell options a variable decides.
        "bash $opts 'awk 1'",
        "\"$BASH\" -c 'awk 1'",
    ] {
        let why = forbidden_command(line);
        assert!(
            why.as_ref()
                .is_some_and(|w| !w.starts_with("shfmt cannot parse")),
            "the runner check must reject {line}, got {why:?}"
        );
    }

    // `$((` opening `$( (…) …)`, a substitution running a subshell: bash runs
    // the awk, shfmt reads arithmetic and refuses the line, and a script the
    // check cannot read is reported.
    for line in [
        "x=$((cd d; awk -f p f) )",
        "x=$((cd d; echo \"))\"); awk -f p f)",
    ] {
        let why = forbidden_command(line);
        assert!(
            why.as_ref()
                .is_some_and(|w| w.starts_with("shfmt cannot parse it: 1:")),
            "{line} must be reported with shfmt's message, got {why:?}"
        );
    }

    for line in [
        "# awk is named in this comment",
        "run_scanner violations -f \"$LIB_DIR/rust-lex.awk\" -f - \"${FILES[@]}\"",
        "collect_files FILES -rlE --include='*.rs' -- 'x' crates",
        "grep -qE -- \"task: ${target}\" <<< \"$combined\"",
        "LIB_DIR=\"$(cd \"$(dirname \"${BASH_SOURCE[0]}\")\" && pwd)/lib\"",
        "while read -r l; do :; done <<< \"$mod_decls\"",
        "command -v awk > /dev/null 2>&1",
        "type gawk",
        "hash mawk 2>/dev/null",
        "which nawk",
        "# a swallowed failure looks like `|| true` — never write one",
        "arr+=(\"$f\")",
        "case \"$x\" in awk) ;; esac",
        "grep -rn -- '-exec awk' .claude/scripts",
        "re='a\\|\\|b'",
        "x='a||$b'",
        "x=\"a||$b\"",
        "bump_re+=\"$sp\"'\\|\\|'\"$sp$(fmt_arm 'github\\.repository'\"$sp\")$sp\"'\\}\\}$'",
        "x=\"$(dirname \"$f\")$suffix\"",
        "mapfile -t f < <(sort list)$rest",
        "n=$(($count + 1))",
        "n=\"$(($count + 1))\"",
        "x=`dirname f`$y",
        "x=\"`dirname f`$y\"",
        "x=$(\n  dirname f\n)$y",
        "n=$(( (1 + 2) * $count ))$y",
        "(( (n + 1) > 0 ))",
        "arr=(\n  \"$a\"\n)",
        "arr+=(\n  \"$a\"\n  \"$(dirname f)\"\n)",
        "x=`echo \\`dirname f\\``$y",
        // Arithmetic across lines.
        "n=$((\n  $n * 2\n))",
        "cat <<'AWK'\n{ print $0 }\nAWK",
        // A wrapper's option value or operand that an expansion decides is no
        // command word, and neither is a `NAME=` word whose value is one.
        "nice -n \"$n\" sort f",
        "xargs -n \"$n\" echo",
        "env LC_ALL=\"$loc\" sort f",
        "timeout \"$t\" sort f",
        "sudo -u \"$user\" sort f",
        "timeout 5 sort f",
        "flock /tmp/l sort f",
        // A script string that runs nothing refused, a script file, a reset trap.
        "bash -c 'sort f'",
        "trap 'rm -f \"$tmp\"' EXIT",
        "trap \"rm -rf '$dir'\" RETURN",
        "trap - EXIT",
        "bash script.sh",
        "bash -o pipefail script.sh",
        // An escaped backtick inside double quotes one backtick level in is a
        // literal backtick, which bash prints.
        "x=`printf '%s' \"a\\\\\\`b\"`",
        // Braces with no comma, and quoted braces, expand to nothing.
        "find . -exec sort {} +",
        "printf '%s' '{awk,}'",
        "echo {a,b}",
        // Brace expansion makes `sort` the command and `awk` its argument.
        "{sort,awk} 1",
        // The program a script exists to run, marked.
        "# runner-ok: the test binary is what this audit measures\n\"$bin\" --list",
        "bash -c 'exec \"$1\" --list' _ \"$bin\" # runner-ok: the test binary",
        "# runner-ok: the test binary\nbash -c 'exec \"$1\" --list' _ \"$bin\"",
        // `command` with `-v` or `-V` in any spelling prints and runs nothing.
        "command -V awk",
        "command -pv awk",
        "command -p -v awk",
        "command -pV awk",
        // A shell with a script file, `-c` with nothing to run, a quoted
        // heredoc running nothing refused, a wrapper's operand-like value.
        "bash -euo pipefail script.sh",
        "bash -- script.sh",
        "bash <<'EOF'\nsort f\nEOF",
        "sh -s <<< 'sort f'",
        "watch -n 2 'sort f'",
        "hyperfine 'sort f'",
        "env - sort f",
        "{a..c} 1",
        "$'sort' f",
        // The words after su's user run a script file named awk, not awk.
        "su root awk 1",
        "runuser -u x -- sort f",
        // The bash running the script, with a script operand.
        "\"$BASH\" \"$SCRIPT_DIR/audit-path-stub-serial.sh\" --records \"$ROOT\"",
        "xargs sh -c 'sort f'",
        "find . -exec sh -c 'sort \"$1\"' _ {} \\;",
    ] {
        assert!(
            forbidden_command(line).is_none(),
            "the runner check must accept {line}, got {:?}",
            forbidden_command(line)
        );
    }

    // Bash's ANSI-C text: a NUL ends the word, and an escape with no digit
    // after it is kept as written.
    assert_eq!(ansi_c("awk\\0zz"), "awk");
    assert_eq!(ansi_c("awk\\c@x"), "awk");
    assert_eq!(ansi_c("\\x"), "\\x");
    assert_eq!(ansi_c("\\u"), "\\u");
    assert_eq!(ansi_c("\\Ug"), "\\Ug");
    assert_eq!(ansi_c("a\\c"), "a\\c");

    // A reason inside nested script strings carries the suffix once, with the
    // depth; a shell's stdin from a file names the redirect.
    for (line, why) in [
        // The marker exempts only the statement it trails.
        (
            "\"$Y\" 1; \"$X\" 2 # runner-ok: x",
            "a variable in command position (`\"$Y\"`)",
        ),
        (
            "bash $opts 'awk 1'",
            "shell options from a variable the check cannot read (`bash $opts`)",
        ),
        (
            "printf 'awk 1\\0' | xargs -0 sh -c",
            "a shell whose script string comes from the words xargs appends, which the check cannot read (`sh -c`)",
        ),
        (
            "find . -exec sh -c {} +",
            "a shell whose script string comes from the words find -exec appends, which the check cannot read (`sh -c`)",
        ),
        (
            "su -s /usr/bin/awk root",
            "awk invoked directly (`/usr/bin/awk`, as the shell)",
        ),
        (
            "bash -c 'awk 1'",
            "awk invoked directly (`awk`), in a script string",
        ),
        (
            "bash -c \"bash -c 'awk 1'\"",
            "awk invoked directly (`awk`), in a script string (depth 2)",
        ),
        (
            "bash -c \"bash -c \\\"bash -c 'awk 1'\\\"\"",
            "awk invoked directly (`awk`), in a script string (depth 3)",
        ),
        (
            "bash < prog.sh",
            "a shell reading its program from a file the check does not read (`bash < prog.sh`)",
        ),
        (
            "echo x | sh",
            "a shell reading its program from stdin the check cannot read (`sh`)",
        ),
    ] {
        assert_eq!(forbidden_command(line).as_deref(), Some(why), "{line}");
    }
}

/// The companion to `a_scanner_that_cannot_load_its_awk_library_fails_loudly`
/// for the other half of a scanner: its own program text. The library
/// directory is copied whole here, so the libraries load and the ONLY breakage
/// is the inline program — the same failure a bad dynamic regex or a mistyped
/// function produces.
#[test]
fn a_scanner_whose_inline_program_is_broken_fails_loudly() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let scripts = repo.join(".claude/scripts");
    let dir = TempDir::new().expect("temp dir");
    let lib = dir.path().join("lib");
    std::fs::create_dir(&lib).expect("lib dir");
    for entry in std::fs::read_dir(scripts.join("lib")).expect("lib dir") {
        let src = entry.expect("lib entry").path();
        std::fs::copy(&src, lib.join(src.file_name().expect("file name"))).expect("copy lib file");
    }

    const SCRIPT: &str = "audit-log-status.sh";
    let body = std::fs::read_to_string(scripts.join(SCRIPT)).expect("script body");
    let broken = body.replacen("<<'AWK'\n", "<<'AWK'\n(((\n", 1);
    assert_ne!(
        broken, body,
        "{SCRIPT} no longer opens its program with <<'AWK'"
    );
    let copy = dir.path().join(SCRIPT);
    std::fs::write(&copy, broken).expect("write the broken copy");

    let out = bash()
        .arg(&copy)
        .arg(&repo)
        .output()
        .expect("running the broken scanner");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(2),
        "a syntax error in the program must exit 2 (the violations-found code is 1).\n{stdout}{stderr}"
    );
    assert!(
        stderr.contains("audit-log-status: awk scanner exited")
            && stderr.contains("the scan did not run"),
        "the runner must name the script and say the scan did not run, got: {stderr}"
    );
    assert!(
        stderr.contains("awk:"),
        "awk's own diagnostic must stay visible, got: {stderr}"
    );
}

/// Whether the tools the lockstep audit runs are on `PATH`: yq and jq, and
/// shfmt, through whose syntax tree check 13 reads every clippy command. A
/// missing yq or jq skips; shfmt is held as [`shfmt_available`] holds it, so
/// under `CI` these tests cannot pass with check 13 unread.
fn lockstep_tools_available() -> bool {
    for tool in ["yq", "jq"] {
        if Command::new(tool).arg("--version").output().is_err() {
            eprintln!("{tool} not on PATH; skipping");
            return false;
        }
    }
    shfmt_available()
}

/// Copy the files the lockstep audit reads into a fresh root, so a test can
/// alter one of them without touching the repository.
fn lockstep_root() -> TempDir {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let dir = tempfile::tempdir().expect("lockstep root");
    for rel in [
        ".github/workflows/release.yml",
        ".github/workflows/publish-oidc.yml",
        ".github/workflows/determinism.yml",
        ".github/workflows/ci.yml",
        ".github/workflows/nightly.yml",
        ".github/actions/resolve-release-target/action.yml",
        ".github/actions/setup-rust/action.yml",
        ".claude/scripts/test-os-suite.sh",
        "Taskfile.yml",
        // The scripts the files above run by path, which the lint-flags
        // check reads in turn.
        "scripts/native-object-determinism.sh",
        ".claude/scripts/check-suite-left-no-files.sh",
        ".claude/scripts/coverage-gate.sh",
        ".claude/scripts/coverage-percent.sh",
        ".claude/scripts/publish-coverage.sh",
        ".claude/scripts/test-os.sh",
        ".claude/scripts/lib/plural.sh",
        ".claude/scripts/lib/test-os-env.sh",
        ".claude/scripts/audit-deps-ignores.sh",
        ".claude/scripts/lib/require-bash.sh",
    ] {
        let to = dir.path().join(rel);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::copy(repo.join(rel), &to).unwrap_or_else(|e| panic!("copy {rel}: {e}"));
    }
    dir
}

/// The most audit runs one lockstep test makes. One run takes about 2.5 s on
/// an idle 12-core host and several times that on a loaded 4-core CI runner,
/// whose nextest stops a test at 180 s, so a table of cases is cut into parts
/// of at most this many runs, each part a test of its own.
const LOCKSTEP_RUNS_PER_TEST: usize = 4;

/// How a lockstep case changes the copied file.
enum Change {
    /// The file as copied.
    Unchanged,
    /// `from` replaced by `to`.
    Replace {
        from: String,
        to: String,
        occurs: Occurs,
    },
    /// The whole file, created with its directory when absent.
    Write(String),
}

/// Which occurrences of `from` a [`Change::Replace`] replaces.
enum Occurs {
    /// The first; the file must hold at least one.
    First,
    /// Every one; the file must hold at least one.
    All,
    /// Every one; the file must hold exactly this many.
    Exactly(usize),
}

/// One run of the lockstep audit on a fresh [`lockstep_root`] with one file
/// changed: its exit code, the texts its output holds and the texts it must
/// not hold.
struct LockstepCase {
    rel: String,
    change: Change,
    code: i32,
    present: Vec<String>,
    absent: Vec<String>,
}

impl LockstepCase {
    fn unchanged(rel: &str, code: i32) -> Self {
        Self::new(rel, Change::Unchanged, code)
    }

    fn replace(rel: &str, from: &str, to: &str, code: i32) -> Self {
        Self::replace_occurs(rel, from, to, Occurs::First, code)
    }

    fn replace_occurs(rel: &str, from: &str, to: &str, occurs: Occurs, code: i32) -> Self {
        let change = Change::Replace {
            from: from.to_string(),
            to: to.to_string(),
            occurs,
        };
        Self::new(rel, change, code)
    }

    fn write(rel: &str, text: &str, code: i32) -> Self {
        Self::new(rel, Change::Write(text.to_string()), code)
    }

    fn new(rel: &str, change: Change, code: i32) -> Self {
        Self {
            rel: rel.to_string(),
            change,
            code,
            present: Vec::new(),
            absent: Vec::new(),
        }
    }

    fn with(mut self, texts: &[&str]) -> Self {
        self.present.extend(texts.iter().map(|t| t.to_string()));
        self
    }

    fn without(mut self, texts: &[&str]) -> Self {
        self.absent.extend(texts.iter().map(|t| t.to_string()));
        self
    }

    /// Writes the change into `root`; a file that no longer holds the text a
    /// replacement expects fails the test.
    fn apply(&self, root: &Path) {
        let path = root.join(&self.rel);
        match &self.change {
            Change::Unchanged => {}
            Change::Write(text) => {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, text).unwrap();
            }
            Change::Replace { from, to, occurs } => {
                let text = std::fs::read_to_string(&path).unwrap();
                let found = text.matches(from.as_str()).count();
                let rel = &self.rel;
                let changed = match occurs {
                    Occurs::First => {
                        assert!(found > 0, "{rel} no longer holds {from:?}");
                        text.replacen(from.as_str(), to, 1)
                    }
                    Occurs::All => {
                        assert!(found > 0, "{rel} no longer holds {from:?}");
                        text.replace(from.as_str(), to)
                    }
                    Occurs::Exactly(n) => {
                        assert_eq!(found, *n, "{rel} no longer holds {from:?} {n} times");
                        text.replace(from.as_str(), to)
                    }
                };
                std::fs::write(&path, changed).unwrap();
            }
        }
    }

    fn describe(&self) -> String {
        match &self.change {
            Change::Unchanged => format!("{} unchanged", self.rel),
            Change::Replace { from, to, .. } => format!("{} {from:?} -> {to:?}", self.rel),
            Change::Write(text) => format!("{} written as {text:?}", self.rel),
        }
    }
}

/// Runs every `parts`-th case of `cases` from `part`, each on a root of its
/// own, and reports every case that misses together.
fn run_lockstep_part(cases: &[LockstepCase], part: usize, parts: usize) {
    if !lockstep_tools_available() {
        return;
    }
    let mut misses = Vec::new();
    for case in cases.iter().skip(part).step_by(parts) {
        let root = lockstep_root();
        case.apply(root.path());
        let (code, output) = run_audit("audit-workflow-lockstep.sh", root.path());
        let missing: Vec<&String> = case
            .present
            .iter()
            .filter(|text| !output.contains(text.as_str()))
            .collect();
        let unwanted: Vec<&String> = case
            .absent
            .iter()
            .filter(|text| output.contains(text.as_str()))
            .collect();
        if code != case.code || !missing.is_empty() || !unwanted.is_empty() {
            misses.push(format!(
                "{}: exit {code}, wanted {}; missing {missing:?}; present though unwanted {unwanted:?}:\n{output}",
                case.describe(),
                case.code
            ));
        }
    }
    assert!(misses.is_empty(), "{}", misses.join("\n"));
}

/// A module of tests named `$module`, one per `$part`, which together run
/// every case `$cases` returns, each case in exactly one of them, and the
/// module's `PARTS`, which
/// `every_lockstep_case_table_is_cut_into_parts_of_at_most_four_runs` holds.
macro_rules! lockstep_parts {
    ($module:ident, $cases:ident, [$($part:ident),+ $(,)?]) => {
        mod $module {
            pub(super) const PARTS: usize = [$(stringify!($part)),+].len();
            lockstep_parts!(@part $cases, 0usize, $($part),+);
        }
    };
    (@part $cases:ident, $index:expr, $part:ident $(, $rest:ident)*) => {
        #[test]
        fn $part() {
            super::run_lockstep_part(&super::$cases(), $index, PARTS);
        }
        lockstep_parts!(@part $cases, $index + 1, $($rest),*);
    };
    (@part $cases:ident, $index:expr $(,)?) => {};
}

/// Each lockstep case table fits its parts: a case added past
/// [`LOCKSTEP_RUNS_PER_TEST`] runs a part asks for another part in its
/// `lockstep_parts!` list, so no test runs the audit more often than fits.
#[test]
fn every_lockstep_case_table_is_cut_into_parts_of_at_most_four_runs() {
    for (name, cases, parts) in [
        (
            "clippy_host_os_cases",
            clippy_host_os_cases(),
            lockstep_audit_holds_clippy_on_every_host_os_cases::PARTS,
        ),
        (
            "sccache_guard_cases",
            sccache_guard_cases(),
            lockstep_audit_reads_the_sccache_guard_as_a_conjunction_cases::PARTS,
        ),
        (
            "sccache_probe_cases",
            sccache_probe_cases(),
            lockstep_audit_holds_the_wrapper_export_to_the_sccache_startup_probe_cases::PARTS,
        ),
        (
            "lint_flag_cases",
            lint_flag_cases(),
            lockstep_audit_fails_lint_flags_set_outside_the_repository_configs_cases::PARTS,
        ),
        (
            "mutex_cases",
            mutex_cases(),
            lockstep_audit_holds_the_release_nightly_mutex_and_the_bump_commit_group_cases::PARTS,
        ),
    ] {
        assert!(
            cases.len() <= parts * LOCKSTEP_RUNS_PER_TEST,
            "{name} holds {} cases in {parts} parts, more than {LOCKSTEP_RUNS_PER_TEST} runs a part; add parts to its lockstep_parts! list",
            cases.len()
        );
        assert!(
            cases.len() >= parts,
            "{name} holds {} cases in {parts} parts, so a part runs nothing; remove parts from its lockstep_parts! list",
            cases.len()
        );
    }
}

/// The loop over a case table that a `#[test]` in a `case_tests!` file may
/// not hold.
fn case_table_loop() -> &'static regex::Regex {
    anodizer_core::test_helpers::test_sources::cached_regex(
        r"for\s+[^{;]*?\bin\s+(&?MODES\b|&MODES\[|modes\(\)|&?\[\s*\(?\s*&?(Mode|Layout)::|\[\s*(true|false)\s*,)|for\s+(mode|shape|signer|layout|lockstep|explicit)\s+in\b",
    )
}

/// A test file that cuts its case tables into one test per case through
/// `case_tests!` (`tests/common/mod.rs`) has no `#[test]` that loops a case
/// table: nextest runs each test as a process, so a looped table runs every
/// case's builds, git fixtures and binary runs in series toward the
/// 180-second kill limit of a hosted runner, where one test per case runs
/// them side by side. The release-record and hook-lane tests reached it that
/// way. A file with no `case_tests!` is not read.
#[test]
fn a_test_file_using_case_tests_has_no_test_looping_a_case_table() {
    let loops = case_table_loop();
    for (text, loops_a_table) in [
        ("for mode in MODES {", true),
        ("for mode in &MODES[..2] {", true),
        ("for shape in [\"release\", \"merge\"] {", true),
        (
            "for (mode, layout) in [\n(Mode::Lockstep, Layout::A)] {",
            true,
        ),
        ("for layout in [Layout::A, Layout::B] {", true),
        ("for lockstep in [false, true] {", true),
        ("for (name, ..) in mode.crates {", false),
        ("for rel in mode.toolchain_dirs() {", false),
        ("for args in runs {", false),
    ] {
        assert_eq!(loops.is_match(text), loops_a_table, "{text}");
    }

    let tests_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut files = Vec::new();
    let mut case_modules = 0;
    let mut looping = Vec::new();
    for path in anodizer_core::test_helpers::test_sources::workspace_sources() {
        if path.parent() != Some(tests_dir.as_path()) {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let uses = text
            .lines()
            .filter(|line| line.starts_with("case_tests!("))
            .count();
        if uses == 0 {
            continue;
        }
        case_modules += uses;
        files.push(path.file_name().unwrap().to_string_lossy().to_string());
        let lines: Vec<&str> = text.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            if line.trim() != "#[test]" {
                continue;
            }
            let rest = lines[i + 1..].join("\n");
            let Some(body) = anodizer_core::test_helpers::test_sources::function_bodies(&rest)
                .into_iter()
                .next()
            else {
                continue;
            };
            if loops.is_match(&body) {
                let name = body.lines().next().unwrap_or("").trim().to_string();
                looping.push(format!("{}: {name}", path.display()));
            }
        }
    }
    files.sort();
    for file in [
        "config_below_cargo_root.rs",
        "crate_hook_lanes.rs",
        "determinism_toolchain_files.rs",
        "integration.rs",
        "release_failure_record.rs",
    ] {
        assert!(
            files.iter().any(|f| f == file),
            "{file} cuts its case tables through case_tests!: {files:?}"
        );
    }
    assert!(
        case_modules >= 28,
        "{case_modules} case_tests! modules read in {files:?}"
    );
    assert!(
        looping.is_empty(),
        "a test loops a case table in a file that cuts its tables through case_tests!; give it a case table and a case_tests! module:\n{}",
        looping.join("\n")
    );
}

/// A publish-oidc.yml job that declares no `timeout-minutes` runs under
/// GitHub's 360-minute default, which no waiter covers; the audit names the
/// job and does not read the missing value as 0.
#[test]
fn lockstep_audit_fails_a_publish_oidc_job_without_a_timeout() {
    if !lockstep_tools_available() {
        return;
    }
    let root = lockstep_root();
    let (code, output) = run_audit("audit-workflow-lockstep.sh", root.path());
    assert_eq!(code, 0, "the unaltered copy must pass:\n{output}");

    let oidc = root.path().join(".github/workflows/publish-oidc.yml");
    let text = std::fs::read_to_string(&oidc).unwrap();
    let stripped: String = text
        .lines()
        .filter(|line| !line.trim_start().starts_with("timeout-minutes:"))
        .map(|line| format!("{line}\n"))
        .collect();
    assert_ne!(
        stripped, text,
        "publish-oidc.yml declares no timeout-minutes to strip"
    );
    std::fs::write(&oidc, stripped).unwrap();

    let (code, output) = run_audit("audit-workflow-lockstep.sh", root.path());
    assert_eq!(code, 1, "{output}");
    assert!(
        output.contains("job 'publish-oidc' declares no timeout-minutes"),
        "the finding must name the job:\n{output}"
    );
}

/// Clippy reaches a cfg(windows) spawn only through the Windows-target step
/// and a macOS-only spawn only through the macOS leg's clippy step; the audit
/// fails when either step, the Windows target, the macOS leg or the clippy
/// component on that leg is gone, or a clippy step or job sets
/// continue-on-error. A component list naming clippy on every leg, or an
/// expression whose condition is the macOS leg, passes.
fn clippy_host_os_cases() -> Vec<LockstepCase> {
    let mut cases = Vec::new();
    let ci = ".github/workflows/ci.yml";
    let component = "          components: ${{ matrix.os == 'macos-latest' && 'clippy' || '' }}\n";
    for to in [
        "          components: clippy\n",
        "          components: rustfmt, clippy\n",
        "          components: ${{ runner.os == 'macOS' && 'clippy' || '' }}\n",
        "          components: ${{matrix.os=='macos-latest'&&'clippy'||''}}\n",
        "          components: ${{ runner.os == 'MacOS' && 'clippy' || '' }}\n",
        "          components: ${{ Matrix.OS == 'MACOS-LATEST' && 'clippy' || '' }}\n",
        "          components: ${{ (matrix.os == 'macos-latest') && 'clippy' || '' }}\n",
        "          components: ${{ ((runner.os == 'macos')) && 'clippy' || '' }}\n",
        "          components: ${{ (matrix.os == 'macos-latest' && 'clippy') || '' }}\n",
        "          components: ${{ ((matrix.os == 'macos-latest') && 'clippy' || '') }}\n",
    ] {
        cases.push(LockstepCase::replace(ci, component, to, 0));
    }
    // The macOS clippy step's if: is read as a parsed condition: the
    // expression wrapper, spacing, case and grouping parentheses pass.
    let macos_if = "        if: runner.os == 'macOS'\n        run: task clippy\n";
    for to in [
        "        if: ${{ runner.os == 'macOS' }}\n        run: task clippy\n",
        "        if: ${{runner.os=='MACOS'}}\n        run: task clippy\n",
        "        if: (runner.os == 'macOS')\n        run: task clippy\n",
    ] {
        cases.push(LockstepCase::replace(ci, macos_if, to, 0));
    }
    for (from, to, finding) in [
        (
            macos_if,
            "        if: runner.os == 'macOS' || runner.os == 'Linux'\n        run: task clippy\n",
            "job 'test' must keep its macos-latest leg",
        ),
        (
            macos_if,
            "        if: ${{ runner.os == 'macOS' && inputs.lint == 'true' }}\n        run: task clippy\n",
            "job 'test' must keep its macos-latest leg",
        ),
        (
            macos_if,
            "        if: ${{ !(runner.os == 'macOS') }}\n        run: task clippy\n",
            "job 'test' must keep its macos-latest leg",
        ),
        (
            macos_if,
            "        if: runner.os != 'macOS'\n        run: task clippy\n",
            "job 'test' must keep its macos-latest leg",
        ),
        (
            component,
            "          components: ${{ matrix.os != 'macos-latest' && 'clippy' || '' }}\n",
            "job 'test' must keep its macos-latest leg",
        ),
        (
            component,
            "          components: rustfmt\n",
            "job 'test' must keep its macos-latest leg",
        ),
        (
            "        os: [ubuntu-latest, macos-latest, windows-latest]\n",
            "        os: [ubuntu-latest, windows-latest]\n",
            "job 'test' must keep its macos-latest leg",
        ),
        (
            "        run: task clippy:windows\n",
            "        run: task clippy:windows\n        continue-on-error: true\n",
            "step Clippy (x86_64-pc-windows-gnu) sets continue-on-error",
        ),
        (
            "        if: runner.os == 'macOS'\n        run: task clippy\n",
            "        if: runner.os == 'macOS'\n        run: task clippy\n        continue-on-error: ${{ matrix.os == 'macos-latest' }}\n",
            "step Clippy (macOS) sets continue-on-error",
        ),
        (
            "    name: Clippy\n",
            "    name: Clippy\n    continue-on-error: true\n",
            "job Clippy sets continue-on-error",
        ),
        (
            "        run: task clippy:windows\n",
            "        run: echo skipped\n",
            "job 'clippy' must run 'task clippy:windows'",
        ),
        (
            "          targets: x86_64-pc-windows-gnu\n",
            "",
            "job 'clippy' must run 'task clippy:windows'",
        ),
        (
            "        if: runner.os == 'macOS'\n        run: task clippy\n",
            "        if: runner.os == 'Linux'\n        run: task clippy\n",
            "job 'test' must keep its macos-latest leg",
        ),
        (
            "          components: ${{ matrix.os == 'macos-latest' && 'clippy' || '' }}\n",
            "",
            "job 'test' must keep its macos-latest leg",
        ),
        (
            component,
            "          components: ${{ (matrix.os == 'macos-latest' && 'clippy' || '' }}\n",
            "job 'test' must keep its macos-latest leg",
        ),
        (
            component,
            "          components: ${{ matrix.os == 'macos-latest') && 'clippy' || '' }}\n",
            "job 'test' must keep its macos-latest leg",
        ),
        (
            component,
            "          components: ${{ matrix.os == 'windows-latest' && 'clippy' || '' }}\n",
            "job 'test' must keep its macos-latest leg",
        ),
        (
            "    name: Clippy\n",
            "    continue-on-error: true\n",
            "job clippy sets continue-on-error",
        ),
    ] {
        cases.push(LockstepCase::replace(ci, from, to, 1).with(&[finding]));
    }
    cases
}

lockstep_parts!(
    lockstep_audit_holds_clippy_on_every_host_os_cases,
    clippy_host_os_cases,
    [
        part_1, part_2, part_3, part_4, part_5, part_6, part_7, part_8
    ]
);

/// setup-rust starts sccache and names it as the rustc wrapper under one
/// `if:`, read as a parsed condition: its top-level `&&` must hold both
/// `inputs.sccache == 'true'` and `runner.os != 'Windows'`. An `||` would start
/// sccache on the Windows leg (os error 206) and in every job that did not ask
/// for it, the coverage job included, so it fails, as do a missing term and a
/// negation. Both steps are edited alike, so only the condition differs.
fn sccache_guard_cases() -> Vec<LockstepCase> {
    let mut cases = Vec::new();
    let setup_rust = ".github/actions/setup-rust/action.yml";
    // The guard sits on both sccache steps.
    let guard = "      if: ${{ inputs.sccache == 'true' && runner.os != 'Windows' }}\n";
    let run = |to: &str, code: i32| {
        LockstepCase::replace_occurs(setup_rust, guard, to, Occurs::Exactly(2), code)
    };
    for to in [
        "      if: ${{inputs.sccache=='true'&&runner.os!='Windows'}}\n",
        "      if: ${{ runner.os != 'windows' && inputs.sccache == 'true' }}\n",
        "      if: inputs.sccache == 'true' && runner.os != 'Windows'\n",
        "      if: ${{ (inputs.sccache == 'true') && (runner.os != 'Windows') }}\n",
        "      if: ${{ ((inputs.sccache == 'true' && runner.os != 'Windows')) }}\n",
        "      if: ${{ inputs.sccache == 'true' && runner.os != 'Windows' && inputs.cache == 'true' }}\n",
    ] {
        cases.push(run(to, 0));
    }
    let finding =
        "whose top-level && holds inputs.sccache == 'true' and runner.os != 'Windows', with no ||";
    for to in [
        "      if: ${{ inputs.sccache == 'true' || runner.os != 'Windows' }}\n",
        "      if: ${{ inputs.sccache == 'true' && runner.os != 'Windows' || inputs.cache == 'true' }}\n",
        "      if: ${{ (inputs.sccache == 'true' || inputs.cache == 'true') && runner.os != 'Windows' }}\n",
        "      if: ${{ runner.os != 'Windows' }}\n",
        "      if: ${{ inputs.sccache == 'true' }}\n",
        "      if: ${{ !(inputs.sccache == 'true' && runner.os != 'Windows') }}\n",
        "      if: ${{ inputs.sccache == 'true' && !(runner.os != 'Windows') }}\n",
        "      if: ${{ inputs.sccache == 'true' && runner.os == 'Windows' }}\n",
        "      if: ${{ (inputs.sccache == 'true' && runner.os != 'Windows' }}\n",
        "      if: ${{ inputs.sccache == 'true' && runner.os != 'Windows) }}\n",
    ] {
        cases.push(run(to, 1).with(&[finding]));
    }
    cases
}

lockstep_parts!(
    lockstep_audit_reads_the_sccache_guard_as_a_conjunction_cases,
    sccache_guard_cases,
    [part_1, part_2, part_3, part_4]
);

/// The sccache server reads its storage when it starts and refuses to start
/// when the read fails (GitHub's cache answering `ServerBusy`), which fails
/// every compile run through the wrapper. setup-rust therefore starts the
/// server first, up to three times, and writes `RUSTC_WRAPPER=sccache` only
/// when it started. The audit holds the step's whole `run:` to the lines of
/// `SCCACHE_STEP_BODY`: the step as committed passes, and a line added,
/// changed or moved fails with the line that differs and the expected body.
/// That covers what a reading of single lines passed: a second write ahead
/// of the probe, a write under a split name, a server stopped after it
/// started, and a function standing in for the `sccache` command.
fn sccache_probe_cases() -> Vec<LockstepCase> {
    let setup_rust = ".github/actions/setup-rust/action.yml";
    let first = "        for wait in 0 5 5; do\n";
    let probe =
        "          if started=$(SCCACHE_IDLE_TIMEOUT=0 sccache --start-server 2>&1); then\n";
    let export = "            printf '%s\\n' 'RUSTC_WRAPPER=sccache' >> \"$GITHUB_ENV\"\n";
    let leave = "            exit 0\n";
    let differs = "differs from the lines the audit holds it to at line";
    let body = "Write the step's run: as these lines, or change SCCACHE_STEP_BODY with the reason:\n      for wait in 0 5 5; do\n      sleep \"$wait\"\n      sccache --stop-server >/dev/null 2>&1 || true\n      if started=$(SCCACHE_IDLE_TIMEOUT=0 sccache --start-server 2>&1); then\n      printf '%s\\n' 'RUSTC_WRAPPER=sccache' >> \"$GITHUB_ENV\"\n      exit 0\n      fi\n      done\n";
    let fails = |from: &str, to: &str, line: usize, found: &str, expected: &str| {
        LockstepCase::replace(setup_rust, from, to, 1).with(&[
            &format!("{differs} {line} of its run: (found `{found}`, expected `{expected}`)"),
            body,
        ])
    };
    let ahead = |row: &str, found: &str| {
        fails(
            first,
            &format!("        {row}\n{first}"),
            1,
            found,
            "for wait in 0 5 5; do",
        )
    };
    let write = "printf '%s\\n' 'RUSTC_WRAPPER=sccache' >> \"$GITHUB_ENV\"";
    let split = "echo \"RUSTC_\"\"WRAPPER=sccache\" >> \"$GITHUB_ENV\"";
    vec![
        LockstepCase::unchanged(setup_rust, 0).without(&[differs]),
        // A second write ahead of the probe, whatever the probe answers.
        ahead(write, write),
        // The same write under a name the shell joins.
        ahead(split, split),
        // A function that answers for the sccache command.
        ahead("sccache() { true; }", "sccache() { true; }"),
        // The server stopped after it started, with the wrapper named.
        fails(
            leave,
            &format!("            sccache --stop-server\n{leave}"),
            6,
            "sccache --stop-server",
            "exit 0",
        ),
        // A server that exits idle is started again by a later compile.
        fails(
            probe,
            "          if started=$(sccache --start-server 2>&1); then\n",
            4,
            "if started=$(sccache --start-server 2>&1); then",
            "if started=$(SCCACHE_IDLE_TIMEOUT=0 sccache --start-server 2>&1); then",
        ),
        // The write with no probe in front of it.
        fails(
            probe,
            "          if true; then\n",
            4,
            "if true; then",
            "if started=$(SCCACHE_IDLE_TIMEOUT=0 sccache --start-server 2>&1); then",
        ),
        // The write reached when no try started the server.
        fails(
            &format!("{export}{leave}"),
            &format!("            :\n          else\n{export}"),
            5,
            ":",
            write,
        ),
    ]
}

lockstep_parts!(
    lockstep_audit_holds_the_wrapper_export_to_the_sccache_startup_probe_cases,
    sccache_probe_cases,
    [part_1, part_2, part_3]
);

/// RUSTFLAGS and its kin, CLIPPY_CONF_DIR, CLIPPY_ARGS, CARGO_HOME and a
/// cargo config written outside the checkout take over the repository's cargo
/// and clippy configs, and a clippy command's own flags can lower the spawn
/// lint. The audit fails each spelling in a workflow, an action and the
/// Taskfile, the names case-folded and the commands read through shfmt's
/// syntax tree, and passes the commands and mentions that set nothing. An
/// action yq cannot parse exits 2, never a pass.
fn lint_flag_cases() -> Vec<LockstepCase> {
    let ci = ".github/workflows/ci.yml";
    let tasks = "Taskfile.yml";
    let action = ".github/actions/probe/action.yml";
    let ci_env = "env:\n  CARGO_TERM_COLOR: always\n";
    let job_env = "    timeout-minutes: 30\n    steps:\n";
    let with_job_env =
        |vars: &str| format!("    timeout-minutes: 30\n    env:\n{vars}    steps:\n");
    let clippy_step = "      - name: Clippy\n        run: task clippy\n\n";
    let task_env = "env:\n  ANODIZER_COLOR:";
    let clippy_cmd = "      - cargo clippy --all-targets -- -D warnings\n";
    let windows_cmd = "        cargo clippy --workspace --all-targets --target x86_64-pc-windows-gnu -- -D warnings\n";
    let composite = |body: &str| {
        format!(
            "name: probe\ndescription: probe\nruns:\n  using: composite\n  steps:\n    - shell: bash\n{body}"
        )
    };
    let passing: &[(&str, &str, &str)] = &[
        (
            tasks,
            clippy_cmd,
            "      - cargo clippy --all-targets -- -Dwarnings -W clippy::pedantic\n",
        ),
        (
            tasks,
            clippy_cmd,
            "      - |\n        cargo clippy --all-targets \\\n          -- --deny warnings\n",
        ),
        (
            tasks,
            clippy_cmd,
            "      - cargo clippy --all-targets -- -D warnings\n      - echo \"cargo clippy is run with -D warnings; -A is not passed\"\n",
        ),
        // `-W <lint>` leaves the lint an error under -D warnings, and a
        // `-W warnings` before `-D warnings` is overridden by it.
        (
            tasks,
            clippy_cmd,
            "      - cargo clippy --all-targets -- -D warnings -W clippy::disallowed_methods --warn=clippy::all\n",
        ),
        (
            tasks,
            clippy_cmd,
            "      - cargo clippy --all-targets -- -W warnings -D warnings\n",
        ),
        // A quoted command is read as the shell reads it.
        (
            tasks,
            clippy_cmd,
            "      - sh -c \"cargo clippy --all-targets -- -D warnings\"\n",
        ),
        (
            tasks,
            clippy_cmd,
            "      - cargo +stable --locked clippy --all-targets -- -D warnings\n",
        ),
        (
            ci,
            ci_env,
            "env:\n  CARGO_TERM_COLOR: always\n  RUSTDOCFLAGS: -D warnings\n",
        ),
        // cargo's own -Z, before `clippy`, sets no rustc option.
        (
            tasks,
            clippy_cmd,
            "      - cargo -Zunstable-options clippy --all-targets -- -D warnings\n",
        ),
        // An empty wrapper is the one a key may set.
        (
            ci,
            job_env,
            "    timeout-minutes: 30\n    env:\n      CARGO_BUILD_RUSTC_WRAPPER: \"\"\n      RUSTC_WRAPPER:\n    steps:\n",
        ),
        // A NAME=value word before cargo sets no flag; its name is read.
        (
            tasks,
            clippy_cmd,
            "      - env CARGO_TARGET_DIR=\"$TMP/t\" cargo clippy --all-targets -- -D warnings\n",
        ),
        // A quoted brace is no brace expansion.
        (
            tasks,
            clippy_cmd,
            "      - cargo clippy --all-targets -- -D warnings -W '{a,b}'\n",
        ),
        // A `path` input is no PATH variable.
        (
            ci,
            "          components: clippy\n",
            "          components: clippy\n          path: ./x\n",
        ),
    ];
    // Each case: the file, the text replaced (empty to write the file
    // whole), its replacement, the exit code and a finding the output holds.
    let mut cases: Vec<(String, String, String, i32, String)> = passing
        .iter()
        .map(|(rel, from, to)| {
            (
                rel.to_string(),
                from.to_string(),
                to.to_string(),
                0,
                String::new(),
            )
        })
        .collect();
    let failing: &[(&str, &str, &str, &str)] = &[
        (
            ci,
            ci_env,
            "env:\n  RUSTFLAGS: -A clippy::disallowed_methods\n  CARGO_TERM_COLOR: always\n",
            "sets env.RUSTFLAGS",
        ),
        // A Windows process reads its environment in any case.
        (
            ci,
            ci_env,
            "env:\n  rustflags: -A clippy::disallowed_methods\n  CARGO_TERM_COLOR: always\n",
            "sets env.rustflags",
        ),
        (
            ci,
            job_env,
            &with_job_env("      CARGO_ENCODED_RUSTFLAGS: x\n"),
            "env.CARGO_ENCODED_RUSTFLAGS, which cargo",
        ),
        (
            ci,
            job_env,
            &with_job_env("      Cargo_Home: /x\n"),
            "env.Cargo_Home (which a Windows process reads as CARGO_HOME), which cargo",
        ),
        (
            ci,
            clippy_step,
            "      - name: Clippy\n        run: task clippy\n        env:\n          CLIPPY_CONF_DIR: /x\n\n",
            "env.CLIPPY_CONF_DIR",
        ),
        (
            ci,
            clippy_step,
            "      - name: Clippy\n        run: task clippy\n        env:\n          clippy_args: -Aclippy::all\n\n",
            "env.clippy_args",
        ),
        (
            ci,
            clippy_step,
            "      - name: Clippy\n        run: task clippy\n        env:\n          CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS: -Aclippy::all\n\n",
            "env.CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS",
        ),
        // An action input that exports RUSTFLAGS
        // (actions-rust-lang/setup-rust-toolchain's `rustflags`).
        (
            ci,
            "          components: clippy\n",
            "          components: clippy\n          RustFlags: -Aclippy::all\n",
            "sets jobs.clippy.steps.1.with.RustFlags",
        ),
        (
            ci,
            "        run: task clippy\n\n",
            "        run: |\n          export RUSTFLAGS=\"-A clippy::style\"\n          task clippy\n\n",
            "names RUSTFLAGS",
        ),
        (
            ci,
            "        run: task clippy\n\n",
            "        run: echo \"CARGO_BUILD_RUSTFLAGS=-Awarnings\" >> \"$GITHUB_ENV\" && task clippy\n\n",
            "names CARGO_BUILD_RUSTFLAGS",
        ),
        (
            ci,
            "        run: task clippy\n\n",
            "        run: |\n          echo \"RUSTFLAGS<<EOF\" >> \"$GITHUB_ENV\"\n          echo \"-Aclippy::all\" >> \"$GITHUB_ENV\"\n          echo EOF >> \"$GITHUB_ENV\"\n          task clippy\n\n",
            "names RUSTFLAGS",
        ),
        (
            ci,
            "        run: task clippy\n\n",
            "        run: set rustflags=-Aclippy::all&& task clippy\n\n",
            "names rustflags",
        ),
        (
            ci,
            "        run: task clippy\n\n",
            "        shell: pwsh\n        run: $env:RustFlags = '-Aclippy::all'; task clippy\n\n",
            "names RustFlags",
        ),
        (
            ci,
            "        run: task clippy\n\n",
            "        run: printf '[build]\\nrustflags = [\"-Aclippy::all\"]\\n' >> ~/.cargo/config.toml && task clippy\n\n",
            "names .cargo/config, a cargo config outside",
        ),
        (
            ci,
            "        run: task clippy\n\n",
            "        run: |\n          cat > \"$CARGO_HOME/config.toml\" <<'EOT'\n          [build]\n          EOT\n          task clippy\n\n",
            "names CARGO_HOME",
        ),
        (
            ci,
            "        run: task clippy\n\n",
            "        run: cp ci-cargo.toml ~/.cargo/ && task clippy\n\n",
            "names .cargo/, a cargo config outside",
        ),
        (
            ci,
            "        run: task clippy\n\n",
            "        shell: pwsh\n        run: Copy-Item c.toml $HOME\\.cargo\\config.toml; task clippy\n\n",
            "names .cargo\\config, a cargo config outside",
        ),
        (
            tasks,
            task_env,
            "env:\n  RUSTFLAGS: -A clippy::all\n  ANODIZER_COLOR:",
            "sets env.RUSTFLAGS",
        ),
        (
            tasks,
            "  clippy:\n    desc:",
            "  clippy:\n    vars:\n      CLIPPY_CONF_DIR: /x\n    desc:",
            "sets tasks.clippy.vars.CLIPPY_CONF_DIR",
        ),
        (
            tasks,
            clippy_cmd,
            "      - cargo clippy --all-targets -- -D warnings -A clippy::style\n",
            "whose -A can allow",
        ),
        (
            tasks,
            clippy_cmd,
            "      - cargo clippy --all-targets -- -D warnings -Aclippy::all\n",
            "whose -Aclippy::all can allow",
        ),
        (
            tasks,
            clippy_cmd,
            "      - cargo clippy --all-targets -- -D warnings --allow=warnings\n",
            "whose --allow=warnings can allow",
        ),
        (
            tasks,
            clippy_cmd,
            "      - cargo clippy --all-targets -- -D warnings --cap-lints warn\n",
            "whose --cap-lints caps every lint",
        ),
        (
            tasks,
            clippy_cmd,
            "      - cargo clippy --all-targets \\\n          -- -D warnings --cap-lints=allow\n",
            "whose --cap-lints=allow caps every lint",
        ),
        (
            tasks,
            clippy_cmd,
            "      - cargo clippy --all-targets -- -D warnings --force-warn clippy::disallowed_methods\n",
            "whose --force-warn keeps a lint a warning",
        ),
        (
            tasks,
            clippy_cmd,
            "      - cargo clippy --all-targets -- -D warnings --force-warn=clippy::all\n",
            "whose --force-warn=clippy::all keeps a lint a warning",
        ),
        (
            tasks,
            clippy_cmd,
            "      - cargo clippy --all-targets -- -D warnings -W warnings\n",
            "whose -W warnings after -D warnings",
        ),
        (
            tasks,
            clippy_cmd,
            "      - cargo clippy --all-targets -- -Dwarnings --warn=warnings\n",
            "whose --warn=warnings after -D warnings",
        ),
        (
            tasks,
            clippy_cmd,
            "      - cargo clippy --all-targets --config 'env.CLIPPY_CONF_DIR=\"/x\"' -- -D warnings\n",
            "whose --config can set rustflags",
        ),
        (
            tasks,
            clippy_cmd,
            "      - cargo --config ci.toml clippy --all-targets -- -D warnings\n",
            "whose --config can set rustflags",
        ),
        (
            tasks,
            clippy_cmd,
            "      - cargo +nightly clippy --all-targets -- -D warnings -A clippy::all\n",
            "runs `cargo +nightly clippy --all-targets -- -D warnings -A clippy::all`, whose -A",
        ),
        (
            tasks,
            clippy_cmd,
            "      - cargo-clippy clippy --all-targets -- -D warnings -A clippy::all\n",
            "runs `cargo-clippy clippy --all-targets -- -D warnings -A clippy::all`, whose -A",
        ),
        (
            tasks,
            clippy_cmd,
            "      - '\"$CARGO\" clippy --all-targets'\n",
            "runs `$CARGO clippy --all-targets` without -D warnings",
        ),
        (
            tasks,
            clippy_cmd,
            "      - bash -lc 'cargo clippy --all-targets -- -D warnings --force-warn clippy::style'\n",
            "runs `cargo clippy --all-targets -- -D warnings --force-warn clippy::style`, whose --force-warn",
        ),
        (
            tasks,
            clippy_cmd,
            "      - git ls-files | xargs -r cargo clippy -- -D warnings --cap-lints=warn\n",
            "runs `cargo clippy -- -D warnings --cap-lints=warn`, whose --cap-lints=warn",
        ),
        (
            tasks,
            clippy_cmd,
            "      - |\n        bash <<'EOS'\n        cargo clippy --all-targets -- -D warnings -A clippy::all\n        EOS\n",
            "runs `cargo clippy --all-targets -- -D warnings -A clippy::all`, whose -A",
        ),
        (
            tasks,
            clippy_cmd,
            "      - cargo clippy --all-targets -- -D warnings (\n",
            "holds a script shfmt cannot parse",
        ),
        (
            tasks,
            clippy_cmd,
            "      - cargo clippy --all-targets\n",
            "without -D warnings",
        ),
        (
            tasks,
            windows_cmd,
            "        cargo clippy --workspace --all-targets --target x86_64-pc-windows-gnu -- -W warnings\n",
            "tasks.clippy:windows.cmds.0 runs",
        ),
        (
            tasks,
            clippy_cmd,
            "      - cargo +nightly clippy --all-targets -- -D warnings '-Zcrate-attr=allow(clippy::disallowed_methods)'\n",
            "whose -Zcrate-attr=allow(clippy::disallowed_methods) sets an unstable rustc option",
        ),
        (
            tasks,
            clippy_cmd,
            "      - cargo clippy --all-targets -- -D warnings -Z 'crate-attr=allow(clippy::all)'\n",
            "whose -Z crate-attr=allow(clippy::all) sets an unstable rustc option",
        ),
        (
            tasks,
            task_env,
            "env:\n  RUSTC_BOOTSTRAP: \"1\"\n  ANODIZER_COLOR:",
            "sets env.RUSTC_BOOTSTRAP, which cargo, rustc or clippy reads",
        ),
        (
            ci,
            clippy_step,
            "      - name: Clippy\n        run: task clippy\n        env:\n          RUSTUP_TOOLCHAIN: nightly\n\n",
            "sets jobs.clippy.steps.2.env.RUSTUP_TOOLCHAIN",
        ),
        (
            ci,
            job_env,
            &with_job_env("      RUSTC_WRAPPER: ./wrap.sh\n"),
            "sets jobs.rustdoc.env.RUSTC_WRAPPER to ./wrap.sh, a rustc wrapper cargo runs clippy-driver through",
        ),
        (
            ci,
            job_env,
            &with_job_env("      CARGO_BUILD_RUSTC_WRAPPER: wrap\n"),
            "sets jobs.rustdoc.env.CARGO_BUILD_RUSTC_WRAPPER to wrap, a rustc wrapper",
        ),
        (
            ci,
            job_env,
            &with_job_env("      rustc_workspace_wrapper: ./w\n"),
            "sets jobs.rustdoc.env.rustc_workspace_wrapper (which a Windows process reads as RUSTC_WORKSPACE_WRAPPER) to ./w",
        ),
        (
            tasks,
            task_env,
            "env:\n  RUSTC_WRAPPER: {sh: echo ./w}\n  ANODIZER_COLOR:",
            "sets env.RUSTC_WRAPPER to a map, a rustc wrapper",
        ),
        (
            tasks,
            clippy_cmd,
            "      - RUSTC_WRAPPER=./w cargo clippy --all-targets -- -D warnings\n",
            "names RUSTC_WRAPPER, which cargo, rustc or clippy reads",
        ),
        (
            tasks,
            clippy_cmd,
            "      - cargo clippy --all-targets -- -D warnings {{.CLI_ARGS}}\n",
            "whose word {{.CLI_ARGS}} is not a plain literal (an expansion, a quote split, a brace, an @file or text filled in before the shell runs), so its flags cannot be read; write them literally",
        ),
        (
            tasks,
            clippy_cmd,
            "      - cargo clippy --all-targets -- -D warnings $EXTRA\n",
            "whose word $EXTRA is not a plain literal",
        ),
        (
            tasks,
            clippy_cmd,
            "      - cargo clippy --all-targets -- -D warnings \"$(cat lints)\"\n",
            "whose word $(…) is not a plain literal",
        ),
        (
            tasks,
            task_env,
            "dotenv: ['.env.ci']\nenv:\n  ANODIZER_COLOR:",
            "Taskfile.yml:4 sets dotenv, whose file Task loads into every command's environment",
        ),
        (
            tasks,
            "  clippy:\n    desc:",
            "  clippy:\n    dotenv: ['.env.ci']\n    desc:",
            "sets tasks.clippy.dotenv, whose file Task loads",
        ),
        (
            ci,
            clippy_step,
            "      - name: Clippy\n        run: task clippy\n        env:\n          Path: /shim\n\n",
            "sets jobs.clippy.steps.2.env.Path (which a Windows process reads as PATH), which can put another cargo",
        ),
        (
            ci,
            "          printf '%s\\n' 'C:\\Program Files\\NASM'     >> \"$GITHUB_PATH\"",
            "          printf '%s\\n' 'C:\\Program Files\\NASM2'    >> \"$GITHUB_PATH\"",
            "GITHUB_PATH_WRITES lists `.github/workflows/ci.yml | Ensure clang-cl + nasm present | printf '%s\\n' 'C:\\Program Files\\NASM'     >> \"$GITHUB_PATH\"`, which no step makes any more",
        ),
    ];
    cases.extend(failing.iter().map(|(rel, from, to, finding)| {
        (
            rel.to_string(),
            from.to_string(),
            to.to_string(),
            1,
            finding.to_string(),
        )
    }));
    // Each script runs in bash as written: an escape, an expansion, eval, a
    // here-string, a pipe, xargs, pwsh and cmd.
    let run_step = |cmd: &str| {
        format!(
            "        run: |\n          {}\n\n",
            cmd.replace('\n', "\n          ")
        )
    };
    let mut nested = "cargo clippy -- -D warnings -A x".to_string();
    for _ in 0..5 {
        nested = format!("sh -c '{}'", nested.replace('\'', r"'\''"));
    }
    let failing_scripts: &[(&str, &str)] = &[
        (
            r#"bash -c "sh -c \"cargo clippy --all-targets -- -D warnings -A clippy::all\"""#,
            "runs `cargo clippy --all-targets -- -D warnings -A clippy::all`, whose -A",
        ),
        (
            r"sh -c cargo\ clippy\ --all-targets\ --\ -D\ warnings\ -A\ clippy::all",
            "runs `cargo clippy --all-targets -- -D warnings -A clippy::all`, whose -A",
        ),
        (
            r#"sh -c "sh -c 'sh -c \"cargo clippy -- -A x\"'""#,
            "runs `cargo clippy -- -A x`, whose -A",
        ),
        (
            r"c\argo clippy --all-targets -- -D warnings -A clippy::all",
            "runs `cargo clippy --all-targets -- -D warnings -A clippy::all`, whose -A",
        ),
        (
            r"cargo cl\ippy --all-targets -- -D warnings -A x",
            "runs `cargo clippy --all-targets -- -D warnings -A x`, whose -A",
        ),
        (&nested, "nests script strings more than four deep"),
        (
            "cargo clippy --all-targets -- -D warnings ${{ matrix.extra }}",
            "whose word ${{ … }} is not a plain literal",
        ),
        (
            r#""$CG" clippy --all-targets -- -D warnings"#,
            "runs `$CG clippy --all-targets -- -D warnings`, whose word $CG is not a plain literal",
        ),
        (
            "X=-A\nbash <<EOF\ncargo clippy --all-targets -- -D warnings $X clippy::all\nEOF",
            "whose word $X is not a plain literal",
        ),
        (
            r#"eval "cargo clippy --all-targets -- -D warnings -A clippy::all""#,
            "runs `cargo clippy --all-targets -- -D warnings -A clippy::all`, whose -A",
        ),
        (
            r#"bash <<< "cargo clippy --all-targets -- -D warnings -A clippy::all""#,
            "runs `cargo clippy --all-targets -- -D warnings -A clippy::all`, whose -A",
        ),
        (
            "echo 'cargo clippy --all-targets -- -D warnings -A clippy::all' | bash",
            "runs a shell reading its program from stdin the check cannot read",
        ),
        (
            "bash -s < lint.sh # runs clippy",
            "runs a shell reading its program from a file the check does not read",
        ),
        (
            "echo -A clippy::all | xargs cargo clippy --all-targets -- -D warnings",
            "runs `cargo clippy --all-targets -- -D warnings` under xargs, which adds words it reads from stdin",
        ),
        (
            r#"pwsh -Command "cargo clippy --all-targets -- -D warnings -A clippy::all""#,
            "runs `cargo clippy --all-targets -- -D warnings -A clippy::all`, whose -A",
        ),
        (
            r#"cmd /c "cargo clippy --all-targets -- -D warnings -A clippy::all""#,
            "runs `cargo clippy --all-targets -- -D warnings -A clippy::all`, whose -A",
        ),
        (
            "clippy-driver --edition 2021 -D warnings -A clippy::all src/main.rs",
            "runs `clippy-driver --edition 2021 -D warnings -A clippy::all src/main.rs`, whose -A",
        ),
        (
            "C:/cargo/bin/cargo.exe clippy -- -D warnings --cap-lints allow",
            "runs `C:/cargo/bin/cargo.exe clippy -- -D warnings --cap-lints allow`, whose --cap-lints",
        ),
        (
            "export RUSTC_BOOTSTRAP=1 && task clippy",
            "names RUSTC_BOOTSTRAP, which cargo, rustc or clippy reads",
        ),
        (
            r#"echo "$PWD/shim" >> "$GITHUB_PATH" && task clippy"#,
            "names GITHUB_PATH, whose directories a later step finds its cargo and cargo-clippy in",
        ),
        (
            r#"echo "" > crates/core/.clippy.toml && task clippy"#,
            "names .clippy.toml, a clippy config a step can write or move",
        ),
        (
            "mv clippy.toml clippy.off && task clippy",
            "names clippy.toml, a clippy config a step can write or move",
        ),
        (
            r#"export PATH="$PWD/shim:$PATH" && task clippy"#,
            "sets PATH, which can put another cargo or cargo-clippy ahead of the real one",
        ),
        // Every word of a cargo invocation is a plain literal: an escape, a
        // quote split, `$'…'`, `$"…"`, a brace and an `@file` are refused
        // whatever they render to.
        (
            r"c\argo clippy --all-targets -- -D warnings",
            "runs `cargo clippy --all-targets -- -D warnings`, whose word cargo is not a plain literal",
        ),
        (
            "cargo cl$'i'ppy -- -D warnings --cap-lints=allow",
            "whose word clippy is not a plain literal",
        ),
        (
            "cargo cl${E}ippy -- -D warnings --cap-lints=allow",
            "whose word cl$Eippy is not a plain literal",
        ),
        (
            r"cargo $'cl\x69ppy' -- -D warnings --cap-lints=allow",
            r"whose word $'cl\x69ppy' is not a plain literal",
        ),
        (
            r#"cargo cl$"i"ppy -- -D warnings --cap-lints=allow"#,
            "whose word clippy is not a plain literal",
        ),
        (
            "cargo clippy -- -D warnings {-A,clippy::all}",
            "whose word {-A,clippy::all} is not a plain literal",
        ),
        (
            "cargo clippy --all-targets -- -D warnings @lint.args",
            "whose word @lint.args is not a plain literal",
        ),
        (
            r#"eval "$CMD""#,
            "runs `$CMD`, whose word $CMD is not a plain literal",
        ),
        // A name is read in the word the shell renders, so a quote split or
        // a brace hides none, and a name an expansion decides is refused.
        (
            r#"env "RUST""FLAGS=--cap-lints=allow" cargo clippy -- -D warnings"#,
            "names RUSTFLAGS, which cargo",
        ),
        (
            r#"export "RUST""FLAGS=--cap-lints=allow"; task clippy"#,
            "names RUSTFLAGS, which cargo",
        ),
        (
            r#"echo "RUST""FLAGS=--cap-lints=allow" >> "$GITHUB_ENV""#,
            "names RUSTFLAGS, which cargo",
        ),
        (
            "touch crates/core/.clippy.{toml,}",
            "names .clippy.toml, a clippy config",
        ),
        (
            r#"touch crates/core/.clip""py.toml"#,
            "names .clippy.toml, a clippy config",
        ),
        (
            "export R${X}USTFLAGS=1",
            "sets R$XUSTFLAGS=1, whose name an expansion or a brace decides",
        ),
        // A program the scan cannot read is refused: an alias, a source of
        // a process substitution or of a file it does not read, and a shell
        // running a file; `env -S`, watch and hyperfine operands are read.
        (
            r#"shopt -s expand_aliases; alias c="cargo clippy -- -D warnings -A clippy::all"; c"#,
            "defines an alias, whose command the check cannot read",
        ),
        (
            r#"source <(printf 'cargo clippy -- -A x')"#,
            "runs or sources $(…), a script file the check does not read",
        ),
        (
            r#"source "$LINT""#,
            "runs or sources $LINT, a script file the check does not read",
        ),
        (
            r#"env -S "cargo clippy -- -D warnings -A x""#,
            "runs `cargo clippy -- -D warnings -A x`, whose -A",
        ),
        (
            r#"watch -g "cargo clippy -- -D warnings -A x""#,
            "runs `cargo clippy -- -D warnings -A x`, whose -A",
        ),
        (
            "hyperfine 'cargo clippy -- -D warnings -A x'",
            "runs `cargo clippy -- -D warnings -A x`, whose -A",
        ),
        (
            "printf 'cargo clippy -A x' > l.sh; bash l.sh",
            "runs or sources l.sh, a script file the check does not read",
        ),
        (
            "bash scripts/lint.sh",
            "runs or sources scripts/lint.sh, a script file the check does not read",
        ),
        (
            "pwsh -Command 'Write-Host (Get-Date)' && task clippy",
            "holds a script shfmt cannot parse",
        ),
        // No job names a rustc wrapper: setup-rust's sccache step is the one
        // write of it.
        (
            r#"echo "RUSTC_WRAPPER=sccache" >> "$GITHUB_ENV""#,
            "names RUSTC_WRAPPER, which cargo",
        ),
    ];
    let step = "        run: task clippy\n\n";
    // A pwsh or cmd step reads a backslash as a path separator.
    for shell in ["pwsh", "cmd"] {
        cases.push((
            ci.to_string(),
            step.to_string(),
            format!(
                "        shell: {shell}\n        run: C:\\cargo\\bin\\cargo.exe clippy -- -D warnings --cap-lints allow\n\n"
            ),
            1,
            "runs `C:/cargo/bin/cargo.exe clippy -- -D warnings --cap-lints allow`, whose --cap-lints".to_string(),
        ));
    }
    for (shell, cmd, finding) in [
        (
            "pwsh",
            r#"Set-Item -Path Env:PATH -Value "C:\shim;$env:PATH"; task clippy"#,
            "sets PATH, which can put another cargo",
        ),
        (
            "pwsh",
            "New-Item env:Path -Value C:/shim; task clippy",
            "sets PATH",
        ),
        (
            "pwsh",
            "set-content ENV:path C:/shim; task clippy",
            "sets PATH",
        ),
        (
            "pwsh",
            "cargo clippy -- -D warnings @a",
            "whose word @a is not a plain literal",
        ),
        (
            "cmd",
            "cargo clippy -- -D warnings %X%",
            "whose word %X% is not a plain literal",
        ),
        (
            "cmd",
            "cargo clippy -- -D warnings ^-A clippy::all",
            "whose word ^-A is not a plain literal",
        ),
    ] {
        cases.push((
            ci.to_string(),
            step.to_string(),
            format!("        shell: {shell}\n        run: {cmd}\n\n"),
            1,
            finding.to_string(),
        ));
    }
    // A clippy run through an action, and sccache or its wrapper set
    // anywhere but setup-rust.
    let setup_rust = ".github/actions/setup-rust/action.yml";
    let guard =
        "      if: ${{ inputs.sccache == 'true' && runner.os != 'Windows' }}\n      uses: mozilla";
    for (rel, from, to, finding) in [
        (
            ci,
            step,
            "        uses: actions-rs/cargo@v1\n        with:\n          command: clippy\n          args: -- -A clippy::all\n\n",
            "runs clippy through actions-rs/cargo@v1, whose flags the check cannot read",
        ),
        (
            ci,
            step,
            "        uses: giraffate/clippy-action@v1\n        with:\n          clippy_flags: -A clippy::all\n\n",
            "runs clippy through giraffate/clippy-action@v1",
        ),
        (
            ci,
            job_env,
            with_job_env("      RUSTC_WRAPPER: sccache\n").as_str(),
            "sets jobs.rustdoc.env.RUSTC_WRAPPER to sccache, a rustc wrapper cargo runs clippy-driver through, which can append any flag to the clippy run. Leave it empty: setup-rust's sccache input names sccache as the wrapper for the job.",
        ),
        (
            ci,
            job_env,
            with_job_env("      RUSTC_WRAPPER: SCCACHE\n").as_str(),
            "sets jobs.rustdoc.env.RUSTC_WRAPPER to SCCACHE",
        ),
        (
            ci,
            step,
            "        uses: mozilla-actions/sccache-action@v0.0.11\n\n",
            "starts sccache outside setup-rust",
        ),
        (
            setup_rust,
            guard,
            "      if: ${{ inputs.sccache == 'true' }}\n      uses: mozilla",
            "must start sccache and run 'Name sccache as the rustc wrapper' under one if:",
        ),
        (
            setup_rust,
            "'RUSTC_WRAPPER=sccache' >> \"$GITHUB_ENV\"",
            "'RUSTC_WRAPPER=${{ runner.os == 'Windows' && '' || 'sccache' }}' >> \"$GITHUB_ENV\"",
            "GITHUB_ENV_WRITES lists `.github/actions/setup-rust/action.yml | Name sccache as the rustc wrapper",
        ),
        (
            setup_rust,
            "'RUSTC_WRAPPER=sccache' >> \"$GITHUB_ENV\"",
            "'RUSTC_WRAPPER=./wrap' >> \"$GITHUB_ENV\"",
            "names RUSTC_WRAPPER, which cargo",
        ),
        // A GITHUB_PATH write is held to the directory its step sets, and
        // the step writes no cargo there.
        (
            setup_rust,
            "dir=\"${RUNNER_TEMP:-/tmp}/shfmt\"",
            "dir=\"$GITHUB_WORKSPACE/shim\"",
            "GITHUB_PATH_WRITES holds step 'Install shfmt' of .github/actions/setup-rust/action.yml to `dir=\"${RUNNER_TEMP:-/tmp}/shfmt\"`",
        ),
        (
            setup_rust,
            "        chmod +x \"${dir}/shfmt\"\n",
            "        chmod +x \"${dir}/shfmt\"\n        printf '#!/bin/sh\\n' > \"$dir/cargo\"\n",
            "writes or names cargo in a step that adds a directory to GITHUB_PATH",
        ),
        (
            tasks,
            task_env,
            "env:\n  CARGO_ALIAS_CLIPPY: run -q --\n  ANODIZER_COLOR:",
            "sets env.CARGO_ALIAS_CLIPPY, which cargo",
        ),
        (
            tasks,
            task_env,
            "includes:\n  extra: ./extra.yml\nenv:\n  ANODIZER_COLOR:",
            "Taskfile.yml includes ./extra.yml, which is not a file the check can read",
        ),
    ] {
        cases.push((
            rel.to_string(),
            from.to_string(),
            to.to_string(),
            1,
            finding.to_string(),
        ));
    }
    for (cmd, finding) in failing_scripts {
        cases.push((
            ci.to_string(),
            step.to_string(),
            run_step(cmd),
            1,
            finding.to_string(),
        ));
    }
    for cmd in [
        r#"sh -c "sh -c 'sh -c \"cargo clippy -- -D warnings\"'""#,
        r#"bash -c "echo hi" && cargo clippy --all-targets -- -D warnings"#,
        r#"cat <<< "cargo clippy -A x" > notes.txt"#,
        "bash .claude/scripts/coverage-percent.sh cobertura.xml",
        r#"bash "$GITHUB_WORKSPACE/.claude/scripts/coverage-percent.sh" cobertura.xml"#,
        "cat <<'EOF' > notes.txt\ncargo clippy -A x (\nEOF",
        "# runner-ok: the probe binary is what this step runs\n\"$BIN\" --exact \"$NAME\"",
    ] {
        cases.push((
            ci.to_string(),
            step.to_string(),
            run_step(cmd),
            0,
            String::new(),
        ));
    }
    // The repository's shell scripts are read for their clippy runs, and one
    // that runs clippy for the names above.
    for (body, code, finding) in [
        (
            "set -e\ncargo clippy --all-targets -- -D warnings -A clippy::all\n",
            1,
            "scripts/lint.sh:2 script runs `cargo clippy --all-targets -- -D warnings -A clippy::all`, whose -A",
        ),
        (
            "export RUSTFLAGS=--cap-lints=allow\ncargo clippy --all-targets -- -D warnings\n",
            1,
            "scripts/lint.sh:1 script names RUSTFLAGS",
        ),
        // A script that runs no clippy is read for the names too: it can
        // write them to GITHUB_ENV or be sourced by one that does.
        (
            "export RUSTFLAGS=-Cdebuginfo=0\necho 'clippy runs in CI'\ncargo build\n",
            1,
            "scripts/lint.sh:1 script names RUSTFLAGS",
        ),
        (
            "echo \"$PWD/shim\" >> \"$GITHUB_PATH\"\n",
            1,
            "scripts/lint.sh:1 script names GITHUB_PATH",
        ),
        // A PATH a script sets reaches only what it runs.
        (
            "PATH=\"$PWD/shim:$PATH\"\ncargo clippy --all-targets -- -D warnings\n",
            1,
            "scripts/lint.sh:1 script sets PATH ahead of a clippy run in the same script",
        ),
        ("export PATH=\"$PWD/bin:$PATH\"\ncargo build\n", 0, ""),
        ("cargo clippy --all-targets -- -D warnings\n", 0, ""),
    ] {
        for rel in [
            "scripts/lint.sh",
            ".claude/scripts/lint.sh",
            "packaging/lint.sh",
            ".github/actions/probe/lint.sh",
            "scripts/lint.bash",
            "scripts/lint",
        ] {
            cases.push((
                rel.to_string(),
                String::new(),
                body.to_string(),
                code,
                finding.replace("scripts/lint.sh", rel),
            ));
        }
    }
    // A script of any other kind: a pwsh or cmd script read by hand only, an
    // awk program starting a command.
    for (rel, body, finding) in [
        (
            "scripts/lint.ps1",
            "cargo clippy -- -A clippy::all\n",
            "scripts/lint.ps1 is a pwsh or cmd script shfmt cannot read",
        ),
        (
            ".claude/scripts/lib/x.awk",
            "{ system(\"cargo clippy -- -A x\") }\n",
            ".claude/scripts/lib/x.awk starts a command from awk",
        ),
    ] {
        cases.push((
            rel.to_string(),
            String::new(),
            body.to_string(),
            1,
            finding.to_string(),
        ));
    }
    // A composite action is read like a workflow, and one yq cannot parse
    // must not read as a pass.
    for (body, code, finding) in [
        (
            "      run: cargo clippy --workspace\n",
            1,
            "runs.steps.0.run runs `cargo clippy --workspace` without -D warnings",
        ),
        (
            "      run: task clippy\n      env:\n        CLIPPY_CONF_DIR: /x\n",
            1,
            "sets runs.steps.0.env.CLIPPY_CONF_DIR",
        ),
        ("      run: cargo clippy -- -D warnings\n", 0, ""),
    ] {
        cases.push((
            action.to_string(),
            String::new(),
            composite(body),
            code,
            finding.to_string(),
        ));
    }
    cases.push((
        action.to_string(),
        String::new(),
        "x: [\n".to_string(),
        2,
        String::new(),
    ));
    cases
        .into_iter()
        .map(|(rel, from, to, code, finding)| {
            let case = if from.is_empty() {
                LockstepCase::write(&rel, &to, code)
            } else {
                LockstepCase::replace(&rel, &from, &to, code)
            };
            if finding.is_empty() {
                case
            } else {
                case.with(&[&finding])
            }
        })
        .collect()
}

lockstep_parts!(
    lockstep_audit_fails_lint_flags_set_outside_the_repository_configs_cases,
    lint_flag_cases,
    [
        part_01, part_02, part_03, part_04, part_05, part_06, part_07, part_08, part_09, part_10,
        part_11, part_12, part_13, part_14, part_15, part_16, part_17, part_18, part_19, part_20,
        part_21, part_22, part_23, part_24, part_25, part_26, part_27, part_28, part_29, part_30,
        part_31, part_32, part_33, part_34, part_35, part_36, part_37, part_38, part_39, part_40,
        part_41, part_42, part_43, part_44, part_45, part_46, part_47, part_48, part_49, part_50,
    ]
);

/// A finding names the file and the line the name or the command sits on,
/// and a Taskfile `includes:` file is read like the root's.
#[test]
fn lockstep_audit_fails_lint_flags_set_outside_the_repository_configs() {
    if !lockstep_tools_available() {
        return;
    }
    let ci = ".github/workflows/ci.yml";
    let tasks = "Taskfile.yml";
    let task_env = "env:\n  ANODIZER_COLOR:";
    let clippy_cmd = "      - cargo clippy --all-targets -- -D warnings\n";
    let edit = |root: &Path, rel: &str, from: &str, to: &str| {
        let path = root.join(rel);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(from), "{rel} no longer holds {from:?}");
        std::fs::write(&path, text.replacen(from, to, 1)).unwrap();
    };
    // A Taskfile `includes:` file is read like the root's.
    let root = lockstep_root();
    edit(
        root.path(),
        tasks,
        task_env,
        "includes:\n  extra: ./extra.yml\nenv:\n  ANODIZER_COLOR:",
    );
    std::fs::write(
        root.path().join("extra.yml"),
        "version: '3'\ntasks:\n  lint:\n    cmds:\n      - cargo clippy -- -D warnings -A clippy::all\n",
    )
    .unwrap();
    let (code, output) = run_audit("audit-workflow-lockstep.sh", root.path());
    assert_eq!(code, 1, "{output}");
    assert!(
        output.contains("./extra.yml:5 tasks.lint.cmds.0 runs `cargo clippy -- -D warnings -A clippy::all`, whose -A"),
        "{output}"
    );
    // A finding names the file and the line the name or the command sits on.
    let root = lockstep_root();
    edit(
        root.path(),
        ci,
        "        run: task clippy\n\n",
        "        run: |\n          task clippy\n          export RUSTFLAGS=-Aclippy::all\n\n",
    );
    edit(
        root.path(),
        tasks,
        clippy_cmd,
        "      - cargo clippy --all-targets -- -D warnings -A clippy::all\n",
    );
    let line_of = |rel: &str, needle: &str| {
        let text = std::fs::read_to_string(root.path().join(rel)).unwrap();
        text[..text.find(needle).expect("the edited line")]
            .matches('\n')
            .count()
            + 1
    };
    let (exported, flagged) = (
        line_of(ci, "export RUSTFLAGS"),
        line_of(tasks, "-A clippy::all"),
    );
    let (code, output) = run_audit("audit-workflow-lockstep.sh", root.path());
    assert_eq!(code, 1, "{output}");
    for finding in [
        format!(
            "lint flags: {ci}:{exported} jobs.clippy.steps.2.run names RUSTFLAGS, which cargo, rustc or clippy reads"
        ),
        format!(
            "lint flags: {tasks}:{flagged} tasks.clippy.cmds.0 runs `cargo clippy --all-targets -- -D warnings -A clippy::all`, whose -A"
        ),
    ] {
        assert!(output.contains(&finding), "{finding}\n{output}");
    }
}

/// The lint-flags check reads every clippy command through jq and shfmt, so
/// a missing tool or a jq run that fails ends the audit with exit 2, never a
/// pass on commands it did not read.
#[test]
fn lockstep_audit_exits_2_when_it_cannot_read_the_clippy_commands() {
    if !lockstep_tools_available() {
        return;
    }
    let find = |tool: &str| -> std::path::PathBuf {
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|dir| dir.join(tool))
            .find(|path| path.is_file())
            .unwrap_or_else(|| panic!("{tool} not on PATH"))
    };
    let bash_program = bash().get_program().to_os_string();
    let bash_path = if Path::new(&bash_program).is_absolute() {
        std::path::PathBuf::from(bash_program)
    } else {
        find("bash")
    };
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../.claude/scripts/audit-workflow-lockstep.sh");
    for missing in ["jq", "shfmt"] {
        let root = lockstep_root();
        let tools = tempfile::tempdir().unwrap();
        for tool in ["dirname", "yq", "jq", "shfmt"] {
            if tool != missing {
                std::os::unix::fs::symlink(find(tool), tools.path().join(tool)).unwrap();
            }
        }
        let out = Command::new(&bash_path)
            .arg(&script)
            .arg(root.path())
            .env("PATH", tools.path())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{missing} missing:\n{text}");
        assert!(
            text.contains(&format!("{missing} is required but not found on PATH")),
            "{missing} missing:\n{text}"
        );
    }
    let root = lockstep_root();
    let shim = tempfile::tempdir().unwrap();
    let jq = shim.path().join("jq");
    std::fs::write(
        &jq,
        format!(
            "#!/bin/sh\ncase \"$*\" in *clippy-commands.jq*) exit 5 ;; esac\nexec '{}' \"$@\"\n",
            find("jq").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&jq, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let (code, output) =
        run_audit_with_path("audit-workflow-lockstep.sh", root.path(), Some(shim.path()));
    assert_eq!(code, 2, "{output}");
    assert!(
        output.contains("jq failed on: jq -j --arg mention"),
        "{output}"
    );
}

/// A shfmt release other than the one setup-rust installs may parse a
/// script another way, so the audit compares `shfmt --version` with the
/// `version=` of setup-rust's `Install shfmt` step and exits 2 naming both.
/// The pin is read from that step alone, so a step with no `version=` is
/// exit 2 too.
#[test]
fn lockstep_audit_exits_2_when_the_shfmt_on_path_is_not_the_pinned_release() {
    if !lockstep_tools_available() {
        return;
    }
    let pin = shfmt_pin();
    let setup_rust = ".github/actions/setup-rust/action.yml";
    for (to, needle) in [
        (
            "version=v3.0.0".to_string(),
            format!(
                "shfmt on PATH is {pin}, but {setup_rust} pins v3.0.0, the release CI reads the scripts with. Install it from https://github.com/mvdan/sh/releases/tag/v3.0.0."
            ),
        ),
        (
            "release=v3.0.0".to_string(),
            format!(
                "cannot read the shfmt version from the 'version=' line of {setup_rust}'s 'Install shfmt' step."
            ),
        ),
    ] {
        let root = lockstep_root();
        let path = root.path().join(setup_rust);
        let text = std::fs::read_to_string(&path).unwrap();
        let from = format!("version={pin}");
        assert!(
            text.contains(&from),
            "{setup_rust} no longer holds {from:?}"
        );
        std::fs::write(&path, text.replacen(&from, &to, 1)).unwrap();
        let (code, output) = run_audit("audit-workflow-lockstep.sh", root.path());
        assert_eq!(code, 2, "{to}:\n{output}");
        assert!(output.contains(&needle), "{to}:\n{output}");
    }
}

/// release.yml and nightly.yml share one concurrency group so a nightly
/// publish never runs beside a release. The run CI starts for the version-bump
/// commit goes to a group of its own: inside the shared one it waits as the
/// pending run, a nightly cancels it, and the cancelled run turns the README
/// Release badge red. The audit holds both halves.
fn mutex_cases() -> Vec<LockstepCase> {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let nightly = ".github/workflows/nightly.yml";
    let release = ".github/workflows/release.yml";
    let displaced = "bump-commit displacement";
    let drift = "mutex drift";
    // The unaltered copy passes.
    let mut cases = vec![LockstepCase::unchanged(release, 0)];

    let shared = "group: release-${{ github.repository }}";
    let nightly_group =
        |to: &str, code: i32| LockstepCase::replace_occurs(nightly, shared, to, Occurs::All, code);
    cases.push(
        nightly_group("group: nightly-${{ github.repository }}", 1)
            .with(&[drift])
            .without(&[displaced]),
    );

    let text = std::fs::read_to_string(repo.join(release)).unwrap();
    let start = text
        .find("  group: >-\n")
        .expect("release.yml folded group");
    let end = start
        + text[start..]
            .find("  cancel-in-progress:")
            .expect("cancel-in-progress after the group");
    // A release group without the bump-commit branch.
    let reverted = format!("{}  {shared}\n{}", &text[..start], &text[end..]);
    cases.push(
        LockstepCase::write(release, &reverted, 1)
            .with(&[displaced])
            .without(&[drift]),
    );

    // An inverted bump-commit condition.
    cases.push(
        LockstepCase::replace(release, "${{ startsWith(", "${{ !startsWith(", 1)
            .with(&[displaced])
            .without(&[drift]),
    );

    // A line break after each comma and spaces inside the parentheses: a
    // literal block keeps the newlines in the rendered group.
    let reflowed = format!(
        "{}  group: |-\n    ${{{{ startsWith( github.event.workflow_run.head_commit.message,\n      'chore(release): bump' )\n    &&  format( 'release-bump-{{0}}',\n      github.run_id ) ||\n    format( 'release-{{0}}',\n      github.repository ) }}}}\n{}",
        &text[..start],
        &text[end..]
    );
    cases.push(LockstepCase::write(release, &reflowed, 0));

    // A nightly group spelled with format renders the same name, one
    // differing only in case is the same group, and context names are
    // looked up in any case.
    for to in [
        "group: ${{ format('release-{0}', github.repository) }}",
        "group: Release-${{ github.repository }}",
        "group: release-${{ GitHub.Repository }}",
    ] {
        cases.push(nightly_group(to, 0));
    }

    // Text before the expression, or a condition in front of the fallback
    // arm, takes a nightly out of the release's group.
    for (group, unreadable) in [
        ("foo-${{ format('release-{0}', github.repository) }}", false),
        (
            "${{ github.event_name == 'schedule' && format('nightly-{0}', github.run_id) || format('release-{0}', github.repository) }}",
            true,
        ),
        (
            "${{ inputs.group || format('release-{0}', github.repository) }}",
            true,
        ),
    ] {
        let case = nightly_group(&format!("group: {group}"), 1)
            .with(&[drift])
            .without(&[displaced]);
        cases.push(if unreadable {
            case.with(&["cannot read"])
        } else {
            case.without(&["cannot read"])
        });
    }

    let with_release_group = |group: &str, code: i32| {
        let changed = format!(
            "{}  group: >-\n    {group}\n{}",
            &text[..start],
            &text[end..]
        );
        LockstepCase::write(release, &changed, code)
    };
    let condition =
        "startsWith(github.event.workflow_run.head_commit.message, 'chore(release): bump')";
    let arms =
        "format('release-bump-{0}', github.run_id) || format('release-{0}', github.repository)";
    let bump_arm = "format('release-bump-{0}', github.run_id)";
    let fallback = "format('release-{0}', github.repository)";
    // Spellings GitHub evaluates to the same group: function and context
    // names in any case, grouping parentheses that keep
    // `(condition && bump) || fallback`, the startsWith subject in any case
    // (startsWith ignores case), the group name in any case (group names are
    // case insensitive) and a `$` in a format literal.
    for group in [
        format!("${{{{ ({condition}) && {arms} }}}}"),
        format!("${{{{ (({condition})) && {arms} }}}}"),
        format!("${{{{ ({condition} && {bump_arm}) || {fallback} }}}}"),
        format!("${{{{ ((({condition}) && ({bump_arm})) || ({fallback})) }}}}"),
        format!(
            "${{{{ {} && {arms} }}}}",
            condition.replace("chore(release): bump", "Chore(Release): Bump")
        ),
        format!(
            "${{{{ {condition} && {bump_arm} || {} }}}}",
            fallback.replace("release-", "Release-")
        ),
        "${{ StartsWith(github.event.workflow_run.head_commit.message, 'chore(release): bump') && Format('release-bump-{0}', github.run_id) || FORMAT('release-{0}', github.repository) }}"
            .to_string(),
        "${{ startsWith(GitHub.Event.Workflow_Run.Head_Commit.Message, 'chore(release): bump') && format('release-bump-{0}', GITHUB.RUN_ID) || format('release-{0}', GitHub.Repository) }}"
            .to_string(),
        format!(
            "${{{{ {condition} && {} || {fallback} }}}}",
            bump_arm.replace("release-bump-{0}", "release-bump-{0}$")
        ),
    ] {
        cases.push(with_release_group(&group, 0));
    }

    // Parentheses that put the fallback inside the bump arm, or that do not
    // balance, change what the expression means.
    for group in [
        format!("${{{{ {condition} && ({arms}) }}}}"),
        format!("${{{{ ({condition} && {arms} }}}}"),
        format!("${{{{ {condition}) && {arms} }}}}"),
        // The counts balance, but the `)` closes before the `||` a `(` the
        // fallback opens after it.
        format!("${{{{ {condition} && {bump_arm}) || ({fallback} }}}}"),
        format!("${{{{ ({condition} && {bump_arm})) || ({fallback}) }}}}"),
        // A parenthesised condition in front of the same fallback-inside-the-
        // bump-arm shape as the first case.
        format!("${{{{ ({condition}) && ({arms}) }}}}"),
    ] {
        cases.push(
            with_release_group(&group, 1)
                .with(&[displaced])
                .without(&[drift]),
        );
    }

    // A bump literal holding `$`, `}}`, `{{` or a doubled quote (GitHub's
    // escaped quote), which GitHub's format reads as text, an escaped brace
    // or one quote, leaves the fallback readable. The bump check reads a
    // literal with no `{` before `{0}`, so `{{0}}` is reported as a
    // displacement; the others are the bump-commit shape.
    for (literal, is_displaced) in [
        ("release-bump-${0}", false),
        ("release-}}-{0}", false),
        ("release-{{0}}-{0}", true),
        ("release-bump-{0}''x", false),
        ("release-''bump-{0}", false),
    ] {
        let group = format!(
            "${{{{ {condition} && {} || {fallback} }}}}",
            bump_arm.replace("release-bump-{0}", literal)
        );
        let case = with_release_group(&group, i32::from(is_displaced)).without(&[drift]);
        cases.push(if is_displaced {
            case.with(&[displaced])
        } else {
            case.without(&[displaced])
        });
    }

    // A doubled quote in the fallback literal is one quote in the name it
    // renders, compared with nightly's.
    cases.push(
        with_release_group(
            &format!(
                "${{{{ {condition} && {bump_arm} || {} }}}}",
                fallback.replace("release-{0}", "release-{0}''x")
            ),
            1,
        )
        .with(&["[release-<repo>'x]"])
        .without(&[displaced]),
    );

    // A second expression in front is part of the shared name, which the
    // audit cannot read; the condition does not run across it.
    cases.push(
        with_release_group(
            &format!("${{{{ inputs.a }}}}-${{{{ {condition} && {arms} }}}}"),
            1,
        )
        .with(&["mutex drift: cannot read"])
        .without(&[displaced]),
    );

    // Text before the expression changes the shared name; the run on the
    // bump commit still gets a group of its own.
    cases.push(
        with_release_group(&format!("x-${{{{ {condition} && {arms} }}}}"), 1)
            .with(&[drift, "[x-release-<repo>]"])
            .without(&[displaced]),
    );

    cases.push(
        with_release_group("${{ inputs.group }}", 1)
            .with(&["mutex drift: cannot read"])
            .without(&[displaced]),
    );
    cases
}

lockstep_parts!(
    lockstep_audit_holds_the_release_nightly_mutex_and_the_bump_commit_group_cases,
    mutex_cases,
    [
        part_1, part_2, part_3, part_4, part_5, part_6, part_7, part_8, part_9
    ]
);

/// `.gitignore` ignores `.claude/scripts/*` and re-includes scripts one by
/// one, so a script the Taskfile runs is absent from a fresh clone until
/// somebody adds its line. Three audit scripts wired into `task lint` and
/// `push-preflight.sh` under `task push` were in that state.
#[test]
fn every_script_the_taskfile_runs_is_neither_ignored_nor_missing() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let taskfile = std::fs::read_to_string(repo.join("Taskfile.yml")).expect("Taskfile.yml");
    let mut scripts: Vec<&str> = taskfile
        .match_indices(".claude/scripts/")
        .map(|(start, _)| {
            let rest = &taskfile[start..];
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || "_./-".contains(c)))
                .unwrap_or(rest.len());
            &rest[..end]
        })
        .collect();
    scripts.sort_unstable();
    scripts.dedup();
    assert!(
        scripts.len() >= 10,
        "the Taskfile names {} scripts",
        scripts.len()
    );
    let mut problems = Vec::new();
    for script in scripts {
        if !repo.join(script).exists() {
            problems.push(format!("{script}: missing"));
            continue;
        }
        let ignored = anodizer_core::test_helpers::spawn::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.args(["-C", repo.to_str().unwrap(), "check-ignore", "-q", script]);
                cmd
            },
            "git check-ignore",
        )
        .status
        .success();
        if ignored {
            problems.push(format!("{script}: ignored by .gitignore"));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// The local targets `audit-gate-mirror.sh` maps the ci.yml jobs to. The
/// fixture Taskfile defines each so the job-level check holds and only the
/// step-level one is under test.
const GATE_MIRROR_TARGETS: &[&str] = &[
    "audit:workflows",
    "fmt:check",
    "clippy",
    "doc",
    "audit:deps",
    "test",
    "package",
    "test:package-acceptance",
    "snapshot",
    "docs:validate-readme",
    "check:config",
    "check:msrv",
    "docs:check",
    "check:native-object-determinism",
    "coverage:gate",
];

/// The step targets of the fixture's parser cases, each defined and reached
/// from `gate` directly.
const GATE_MIRROR_STEP_TARGETS: &[&str] = &[
    "apostrophe",
    "quoted",
    "continued",
    "redirected",
    "piped",
    "wrapped-env",
    "wrapped-sudo",
    "wrapped-exec",
    "wrapped-command",
    "wrapped-nice",
    "wrapped-timeout",
    "backticked",
    "grouped",
    "substituted",
];

/// A repository whose ci.yml `test` job runs `task test`,
/// `task test:brew-style`, a silent target, a target whose cmds only call
/// another target, and a target named after go-task flags, and whose
/// `task gate` reaches every mapped target plus those, `test:brew-style` only
/// when `wire_brew_style` is set. `test:brew-style` is reached through `ci`, a
/// second hop, so the scan has to follow the graph. A commented-out
/// `task` call, one inside a quoted string, a `task` word that is not the
/// first word of its command, a redirection target, a pipe's next command
/// and the value of a value-taking flag name targets nothing defines, so
/// reading any of them fails the audit. The steps also hold a `\`-continued
/// call, an apostrophe inside a double-quoted string before a call, a quoted
/// target, a call behind each of `env`, `sudo`, `exec`, `command`, `nice` and
/// `timeout` with their options, one inside backticks, one inside a
/// `{ …; }` group and one inside a `$(…)` in a double-quoted string, whose
/// trailing word names a target nothing defines.
fn gate_mirror_fixture(wire_brew_style: bool) -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    let workflows = dir.path().join(".github/workflows");
    std::fs::create_dir_all(&workflows).expect("workflows dir");
    std::fs::write(
        workflows.join("ci.yml"),
        "on: push\n\
         jobs:\n  \
           test:\n    \
             runs-on: macos-latest\n    \
             steps:\n      \
               - run: task test\n      \
               - if: runner.os == 'macOS'\n        \
                 run: |\n          \
                   set -eu\n          \
                   task test:brew-style\n      \
               - run: task quiet  # task commented-out\n      \
               - run: echo \"task quoted-out\" && task bundle\n      \
               - run: task -n --taskfile Taskfile.yml flagged -- --extra\n      \
               - run: echo task done\n      \
               - run: \"echo \\\"don't\\\" && task apostrophe\"\n      \
               - run: \"task \\\"quoted\\\"\"\n      \
               - run: |\n          \
                   task --timeout 5s \\\n            \
                     --temp-dir scratch continued\n      \
               - run: task redirected > out.log 2> err.log\n      \
               - run: task piped | tee piped.log\n      \
               - run: env -i FOO=1 BAR=2 task wrapped-env\n      \
               - run: sudo -E -u runner task wrapped-sudo\n      \
               - run: exec task wrapped-exec\n      \
               - run: command task wrapped-command\n      \
               - run: nice -n 5 task wrapped-nice\n      \
               - run: timeout -k 5s 10m task wrapped-timeout\n      \
               - run: echo `task backticked`\n      \
               - run: \"{ task grouped; }\"\n      \
               - run: 'echo \"got $(task substituted) undefined-after\"'\n  \
           snapshot:\n    \
             runs-on: ubuntu-latest\n    \
             steps:\n      \
               - uses: ./.github/actions/anodizer\n        \
                 with:\n          \
                   args: release --snapshot --clean\n",
    )
    .expect("ci.yml");
    let mut taskfile = String::from(
        "version: '3'\ntasks:\n  gate:\n    cmds:\n      - task: ci\n      \
         - task: quiet\n      - task: bundle\n      - task: flagged\n",
    );
    for target in GATE_MIRROR_TARGETS.iter().chain(GATE_MIRROR_STEP_TARGETS) {
        taskfile.push_str(&format!("      - task: {target}\n"));
    }
    taskfile.push_str("  ci:\n    cmds:\n");
    if wire_brew_style {
        taskfile.push_str("      - task: test:brew-style\n");
    } else {
        taskfile.push_str("      - echo no brew style\n");
    }
    // A silent target prints no command line under `-n`, and one whose cmds
    // only call another target prints none of its own.
    taskfile.push_str(
        "  quiet:\n    silent: true\n    cmds:\n      - echo quiet\n  \
         bundle:\n    cmds:\n      - task: leaf\n  \
         leaf:\n    cmds:\n      - echo leaf\n",
    );
    for target in GATE_MIRROR_TARGETS
        .iter()
        .chain(GATE_MIRROR_STEP_TARGETS)
        .chain(&["test:brew-style", "flagged"])
    {
        let cmd = if *target == "snapshot" {
            "anodizer release --snapshot --clean"
        } else {
            "echo ok"
        };
        // An up-to-date target prints `Task "<name>" is up to date` in the dry
        // run and no `[<name>]` line, so the brew-style target carries a
        // passing `status:` to hold that form reachable too.
        let status = if *target == "test:brew-style" {
            "    status:\n      - \"true\"\n"
        } else {
            ""
        };
        taskfile.push_str(&format!("  {target}:\n{status}    cmds:\n      - {cmd}\n"));
    }
    std::fs::write(dir.path().join("Taskfile.yml"), taskfile).expect("Taskfile.yml");
    dir
}

/// The path of `tool` on `PATH`. The gate-mirror audit exits 2 without yq,
/// and a test that skipped there would hide a broken audit on any host that
/// lacks it, so a missing tool fails the test.
fn required_tool(tool: &str) -> String {
    Command::new("sh")
        .args(["-c", &format!("command -v {tool}")])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| panic!("{tool} is required on PATH to test the gate-mirror audit"))
}

/// Run the gate-mirror audit over `root` with `PATH` set to `path`.
fn run_gate_mirror(root: &Path, path: &str) -> (i32, String) {
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(".claude/scripts/audit-gate-mirror.sh");
    let out = bash()
        .arg(&script)
        .arg(root)
        .env("PATH", path)
        .output()
        .expect("run audit-gate-mirror.sh");
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.code().unwrap_or(-1), text)
}

/// A `task <target>` a ci.yml step runs must be reachable from `task gate`,
/// through the `task -n -v gate` dry-run and through the yq scan the audit falls
/// back to where no `task` binary is installed (CI's actionlint job). A
/// fixture whose gate reaches `test:brew-style` two hops down passes; the
/// same fixture with that edge removed fails naming the step.
#[test]
fn the_gate_mirror_audit_requires_every_ci_step_target_in_the_gate() {
    let which = |tool: &str| {
        Command::new("sh")
            .args(["-c", &format!("command -v {tool}")])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    let yq = required_tool("yq");
    let inherited = std::env::var("PATH").unwrap_or_default();
    // The fallback leg: only yq on top of the system directories, so
    // `command -v task` fails inside the script.
    let shim = TempDir::new().expect("shim dir");
    std::os::unix::fs::symlink(&yq, shim.path().join("yq")).expect("yq symlink");
    let without_task = format!("{}:/usr/bin:/bin", shim.path().display());
    let task_hidden = !Command::new("sh")
        .args(["-c", "command -v task"])
        .env("PATH", &without_task)
        .status()
        .map(|s| s.success())
        .unwrap_or(true);

    let mut legs: Vec<(&str, &str)> = Vec::new();
    if which("task").is_some() {
        legs.push(("task -n -v gate", &inherited));
    }
    if task_hidden {
        legs.push(("yq scan", &without_task));
    }
    assert!(
        !legs.is_empty(),
        "neither leg of the audit can run on this host"
    );

    for (leg, path) in legs {
        let wired = gate_mirror_fixture(true);
        let (code, out) = run_gate_mirror(wired.path(), path);
        assert_eq!(
            code, 0,
            "{leg}: a gate reaching every step target passes:\n{out}"
        );
        assert!(
            out.contains("19 `task` step targets"),
            "{leg}: test, test:brew-style (from a multi-line run), quiet, bundle, \
             flagged, apostrophe, quoted, continued, redirected, piped, the six \
             wrapped calls, a backtick, a brace group and a substitution inside a \
             double-quoted string are read, and the commented, quoted, non-leading, \
             redirected, piped, flag-value, wrapper-option and post-substitution \
             words are not:\n{out}"
        );

        let unwired = gate_mirror_fixture(false);
        let (code, out) = run_gate_mirror(unwired.path(), path);
        assert_eq!(
            code, 1,
            "{leg}: a step target outside the gate fails:\n{out}"
        );
        assert!(
            out.contains("a step runs 'task test:brew-style', which does not appear in"),
            "{leg}: the finding names the step target:\n{out}"
        );
        assert!(
            !out.contains("'task test'"),
            "{leg}: a reachable step target is not reported:\n{out}"
        );
    }
}

/// A step whose task target is a GitHub expression, a shell expansion or a
/// quoted name holding a space names no target the audit can check, so the
/// audit stops with exit 2 and names the step.
#[test]
fn the_gate_mirror_audit_refuses_an_expression_target() {
    let yq = required_tool("yq");
    let shim = TempDir::new().expect("shim dir");
    std::os::unix::fs::symlink(&yq, shim.path().join("yq")).expect("yq symlink");
    let path = format!("{}:/usr/bin:/bin", shim.path().display());
    // (the step's run line, the finding the audit prints)
    let cases: &[(&str, &str)] = &[
        (
            "task ${{ matrix.target }}",
            "a step runs 'task ${{matrix.target}}' — cannot resolve expression target.",
        ),
        (
            "task $TARGET",
            "a step runs 'task $TARGET' — cannot resolve expression target.",
        ),
        (
            "task \"$T\"",
            "a step runs 'task $T' — cannot resolve expression target.",
        ),
        (
            "task \"a b\"",
            "a step runs 'task \"a b\"' — target name contains a space.",
        ),
    ];
    for (run, finding) in cases {
        let fixture = gate_mirror_fixture(true);
        let ci = fixture.path().join(".github/workflows/ci.yml");
        let text = std::fs::read_to_string(&ci).expect("ci.yml");
        let step = format!("      - run: '{run}'\n");
        let text = text.replacen(
            "      - run: task test\n",
            &format!("      - run: task test\n{step}"),
            1,
        );
        std::fs::write(&ci, text).expect("ci.yml");
        let (code, out) = run_gate_mirror(fixture.path(), &path);
        assert_eq!(code, 2, "{run}: the target stops the audit:\n{out}");
        assert!(out.contains(finding), "{run}:\n{out}");
    }
}

/// Run `coverage-gate.sh` on a cobertura file measuring 95% with `env` set.
fn run_coverage_gate(env: &[(&str, &str)]) -> (i32, String) {
    let dir = TempDir::new().unwrap();
    let xml = dir.path().join("cobertura.xml");
    std::fs::write(&xml, r#"<coverage line-rate="0.95"></coverage>"#).unwrap();
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.claude/scripts/coverage-gate.sh");
    let mut command = bash();
    command
        .arg(&script)
        .arg(&xml)
        .env_remove("COVERAGE_MINIMUM")
        .env_remove("COVERAGE_FLOOR");
    for (k, v) in env {
        command.env(k, v);
    }
    let out = command.output().unwrap();
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.code().unwrap_or(-1), text)
}

#[test]
fn the_coverage_gate_refuses_the_old_minimum_variable() {
    let (code, text) = run_coverage_gate(&[("COVERAGE_FLOOR", "96")]);
    assert_eq!(code, 2, "{text}");
    assert_eq!(
        text.trim(),
        "COVERAGE_FLOOR was renamed to COVERAGE_MINIMUM; set COVERAGE_MINIMUM instead"
    );
    let (code, text) = run_coverage_gate(&[("COVERAGE_MINIMUM", "96")]);
    assert_eq!(code, 1, "{text}");
    assert_eq!(text.trim(), "coverage 95% (badge 95.0%) below minimum 96%");
    let (code, text) = run_coverage_gate(&[]);
    assert_eq!(code, 0, "{text}");
    assert_eq!(text.trim(), "coverage 95% (badge 95.0%) >= minimum 92.5%");
}

/// Run `check-suite-left-no-files.sh` with `args` in the repository at
/// `repo`, under a global git config of `global_config` alone.
fn run_suite_check(repo: &Path, global_config: &Path, args: &[&str]) -> (i32, String) {
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(".claude/scripts/check-suite-left-no-files.sh");
    let out = bash()
        .arg(&script)
        .args(args)
        .current_dir(repo)
        .env("GIT_CONFIG_GLOBAL", global_config)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .output()
        .expect("running check-suite-left-no-files.sh");
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.code().unwrap_or(-1), text)
}

/// The suite check lists a file the repository's own ignore rules hide
/// (`.gitignore` and `.git/info/exclude`), leaves out one only the user's
/// global excludes cover, says a file found before the suite is stale from
/// an earlier run, and refuses an argument it does not know.
#[test]
fn the_suite_check_reports_the_repositorys_ignored_files_and_not_the_users() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(repo.join("crates/core/dist")).unwrap();
    let init = anodizer_core::test_helpers::spawn::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.arg("init").arg("-q").arg(&repo);
            cmd
        },
        "git init",
    );
    assert!(init.status.success(), "git init: {init:?}");
    let global_excludes = tmp.path().join("global-excludes");
    std::fs::write(&global_excludes, ".DS_Store\n").unwrap();
    let global_config = tmp.path().join("global-config");
    std::fs::write(
        &global_config,
        format!("[core]\n\texcludesFile = {}\n", global_excludes.display()),
    )
    .unwrap();
    std::fs::write(repo.join(".gitignore"), "**/dist/\n").unwrap();
    std::fs::write(repo.join("crates/core/.DS_Store"), "x").unwrap();

    for args in [&[][..], &["--before"][..]] {
        let (code, out) = run_suite_check(&repo, &global_config, args);
        assert_eq!(
            code, 0,
            "{args:?}: a file only the global excludes cover: {out}"
        );
    }

    std::fs::write(repo.join("crates/core/dist/report.json"), "{}").unwrap();
    std::fs::write(repo.join(".git/info/exclude"), "*.local\n").unwrap();
    std::fs::write(repo.join("crates/core/notes.local"), "x").unwrap();
    let (code, out) = run_suite_check(&repo, &global_config, &["--before"]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("crates/core/dist/report.json"), "{out}");
    assert!(out.contains("crates/core/notes.local"), "{out}");
    assert!(!out.contains(".DS_Store"), "{out}");
    assert!(out.contains("stale from an earlier run"), "{out}");
    assert!(!out.contains("run the suite again"), "{out}");
    let (code, out) = run_suite_check(&repo, &global_config, &[]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("crates/core/dist/report.json"), "{out}");
    assert!(!out.contains(".DS_Store"), "{out}");

    for args in [&["--bogus"][..], &["--before", "--before"][..], &[""][..]] {
        let (code, out) = run_suite_check(&repo, &global_config, args);
        assert_eq!(code, 2, "{args:?}: {out}");
        assert!(out.contains("unknown argument"), "{args:?}: {out}");
    }
}

/// Runs `lib/test-os-env.sh`'s reader on an env file, with `preset` already
/// in the environment, and prints each `TEST_OS_*` it names as `NAME=[value]`
/// (`unset` when it is not set).
fn read_test_os_env(body: &str, preset: &[(&str, &str)], names: &[&str]) -> (i32, String) {
    let tmp = TempDir::new().unwrap();
    let file = tmp.path().join("test-os.env");
    std::fs::write(&file, body).unwrap();
    let lib = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(".claude/scripts/lib/test-os-env.sh");
    let mut cmd = bash();
    cmd.arg("-c")
        .arg(
            "source \"$1\"; read_test_os_env \"$2\"; shift 2; \
             for n in \"$@\"; do printf '%s=[%s]\\n' \"$n\" \"${!n-unset}\"; done",
        )
        .arg("_")
        .arg(&lib)
        .arg(&file)
        .args(names);
    for (key, _) in std::env::vars() {
        if key.starts_with("TEST_OS_") {
            cmd.env_remove(key);
        }
    }
    for (key, value) in preset {
        cmd.env(key, value);
    }
    let out = cmd.output().expect("running the test-os env reader");
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.code().unwrap_or(-1), text)
}

/// `.claude/test-os.env` was sourced once, so every spelling a shell accepts
/// for a setting must mean what the shell made of it: a quoted value loses its
/// quotes, an `export` line sets the variable, a `:` default line keeps a value
/// already set, and a trailing comment is no part of the value. A line the
/// reader cannot read ends the run with exit 2 naming it, so a host is never
/// dropped (and its leg reported as unconfigured) without a word.
#[test]
fn the_test_os_env_reader_reads_each_spelling_as_a_shell_would() {
    let names = [
        "TEST_OS_A",
        "TEST_OS_B",
        "TEST_OS_C",
        "TEST_OS_D",
        "TEST_OS_E",
        "TEST_OS_F",
        "TEST_OS_G",
        "TEST_OS_H",
        "TEST_OS_I",
        "TEST_OS_J",
    ];
    let body = "# comment\n\
                \n\
                TEST_OS_A=plain\n\
                export TEST_OS_B=winserver\n\
                TEST_OS_C=\"mbp\"\n\
                export TEST_OS_D='single'  # a trailing comment\n\
                : \"${TEST_OS_E=kept}\"\n\
                : \"${TEST_OS_F=default}\"\n\
                : ${TEST_OS_G:=filled}\n\
                : \"${TEST_OS_H:=empty-filled}\"\n\
                \x20 TEST_OS_I=a#b # a word may hold a hash\n\
                TEST_OS_J=\n";
    let (code, out) = read_test_os_env(
        body,
        &[("TEST_OS_E", "from-env"), ("TEST_OS_H", "")],
        &names,
    );
    assert_eq!(code, 0, "{out}");
    for line in [
        "TEST_OS_A=[plain]",
        "TEST_OS_B=[winserver]",
        "TEST_OS_C=[mbp]",
        "TEST_OS_D=[single]",
        "TEST_OS_E=[from-env]",
        "TEST_OS_F=[default]",
        "TEST_OS_G=[filled]",
        "TEST_OS_H=[empty-filled]",
        "TEST_OS_I=[a#b]",
        "TEST_OS_J=[]",
    ] {
        assert!(out.lines().any(|l| l == line), "{line}:\n{out}");
    }
    // A plain assignment replaces a value the environment set, as sourcing
    // the file did; an empty `=` default keeps an empty one.
    let (code, out) = read_test_os_env(
        "TEST_OS_A=file\n: \"${TEST_OS_B=file}\"\n",
        &[("TEST_OS_A", "env"), ("TEST_OS_B", "")],
        &["TEST_OS_A", "TEST_OS_B"],
    );
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("TEST_OS_A=[file]"), "{out}");
    assert!(out.contains("TEST_OS_B=[]"), "{out}");

    for (line, reason) in [
        ("TEST_OS_A=$HOME", "it is in none of the accepted forms"),
        ("TEST_OS_A=\"a$b\"", "it is in none of the accepted forms"),
        (
            "TEST_OS_A=`hostname`",
            "it is in none of the accepted forms",
        ),
        ("TEST_OS_A=a\\ b", "it is in none of the accepted forms"),
        (
            "TEST_OS_A=\"unclosed",
            "it is in none of the accepted forms",
        ),
        ("TEST_OS_A=two words", "it is in none of the accepted forms"),
        (
            "TEST_OS_A=a; touch x",
            "it is in none of the accepted forms",
        ),
        (
            ": \"${TEST_OS_A-x}\"",
            "it is in none of the accepted forms",
        ),
        ("source other.env", "it is in none of the accepted forms"),
        ("PATH=/x", "it sets PATH, which is not a TEST_OS_ setting"),
        (
            "export OTHER=1",
            "it sets OTHER, which is not a TEST_OS_ setting",
        ),
    ] {
        let (code, out) = read_test_os_env(&format!("# first\n{line}\n"), &[], &["TEST_OS_A"]);
        assert_eq!(code, 2, "{line}:\n{out}");
        assert!(
            out.contains(&format!("line 2 cannot be read ({reason}): {line}")),
            "{line}:\n{out}"
        );
        assert!(
            out.contains("test-os: accepted lines are blank lines, # comments"),
            "{line}:\n{out}"
        );
    }

    // A file saved with CRLF endings is refused on its first setting, and the
    // carriage return a terminal would print invisibly is shown as \r.
    let (code, out) = read_test_os_env("# first\r\nTEST_OS_A=mbp\r\n", &[], &["TEST_OS_A"]);
    assert_eq!(code, 2, "{out}");
    assert!(
        out.contains(
            "line 2 cannot be read (it is in none of the accepted forms): TEST_OS_A=mbp\\r\n"
        ),
        "{out}"
    );
    assert!(!out.contains('\r'), "{out:?}");
}

/// A configured host that does not answer never ran its suite, so the gate
/// reports the leg as not run and ends INCOMPLETE with exit 1, never PASS.
/// The run uses a copy of the script in a scratch repository whose suite
/// passes at once and an `ssh` that never connects; the hosts are set with
/// the `export` and quoted spellings the env file reader once misread.
#[test]
fn the_test_os_gate_reports_an_unreachable_configured_host_as_not_run() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let scripts = repo.join(".claude/scripts");
    std::fs::create_dir_all(scripts.join("lib")).unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.claude/scripts");
    for rel in ["test-os.sh", "lib/plural.sh", "lib/test-os-env.sh"] {
        std::fs::copy(source.join(rel), scripts.join(rel)).unwrap();
    }
    std::fs::write(scripts.join("test-os-suite.sh"), "exit 0\n").unwrap();
    std::fs::write(
        repo.join(".claude/test-os.env"),
        "export TEST_OS_WINDOWS_HOST=winbox\nTEST_OS_MACOS_HOST=\"macbox\" # the mac\n",
    )
    .unwrap();
    for args in [
        &["init", "-q"][..],
        &["add", "-A"][..],
        &["commit", "-q", "-m", "fixture"][..],
    ] {
        let out = anodizer_core::test_helpers::spawn::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.args(args).current_dir(&repo);
                cmd
            },
            "git fixture",
        );
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }
    let stubs = tmp.path().join("stubs");
    std::fs::create_dir_all(&stubs).unwrap();
    // The gate waits 3 s between its three connect attempts to a host, so a
    // `sleep` that returns at once keeps the four runs from waiting 24 s.
    for (tool, code) in [("ssh", 255), ("scp", 255), ("sleep", 0)] {
        let stub = stubs.join(tool);
        std::fs::write(&stub, format!("#!/bin/sh\nexit {code}\n")).unwrap();
        std::fs::set_permissions(&stub, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
    }
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let run_gate = |env: &[(&str, &str)]| {
        let mut cmd = bash();
        cmd.arg(scripts.join("test-os.sh"))
            .current_dir(&repo)
            .env("HOME", &home)
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    stubs.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            );
        for (key, _) in std::env::vars() {
            if key.starts_with("TEST_OS_") {
                cmd.env_remove(key);
            }
        }
        for (key, value) in env {
            cmd.env(key, value);
        }
        let out = cmd.output().expect("running test-os.sh");
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        (out.status.code(), text)
    };
    let replaced_note = |var: &str, host: &str| {
        format!(
            ".claude/test-os.env sets {var} on a line that replaces the environment's value, so {var}= on the command line is not taken; write that line as : \"${{{var}={host}}}\" to let the command line decide"
        )
    };
    let (code, text) = run_gate(&[]);
    assert_eq!(code, Some(1), "{text}");
    for needle in [
        "NOT RUN windows (winbox unreachable)",
        "NOT RUN macos (macbox unreachable)",
        "local      PASS",
        "windows    NOT-RUN(unreachable)",
        "macos      NOT-RUN(unreachable)",
        "macos is configured (macbox) but did not answer, so its suite did not run; to run without it: TEST_OS_MACOS_HOST= task test:os",
        &replaced_note("TEST_OS_MACOS_HOST", "macbox"),
        &replaced_note("TEST_OS_WINDOWS_HOST", "winbox"),
        "GATE INCOMPLETE (1 leg passed, not run: windows macos)",
    ] {
        assert!(text.contains(needle), "{needle}:\n{text}");
    }
    assert!(!text.contains("GATE PASS"), "{text}");

    // A name the file assigns twice is named once.
    std::fs::write(
        repo.join(".claude/test-os.env"),
        "TEST_OS_MACOS_HOST=macbox\nTEST_OS_MACOS_HOST=macbox\n",
    )
    .unwrap();
    let (code, text) = run_gate(&[]);
    assert_eq!(code, Some(1), "{text}");
    assert_eq!(
        text.matches(&replaced_note("TEST_OS_MACOS_HOST", "macbox"))
            .count(),
        1,
        "{text}"
    );

    // A host set with the `:` default form gives way to the command line, so
    // the advice is the command alone, and following it drops the leg.
    std::fs::write(
        repo.join(".claude/test-os.env"),
        ": \"${TEST_OS_MACOS_HOST=macbox}\"\n",
    )
    .unwrap();
    let (code, text) = run_gate(&[]);
    assert_eq!(code, Some(1), "{text}");
    assert!(
        text.contains("to run without it: TEST_OS_MACOS_HOST= task test:os"),
        "{text}"
    );
    assert!(!text.contains("replaces the environment's value"), "{text}");
    let (code, text) = run_gate(&[("TEST_OS_MACOS_HOST", "")]);
    assert_eq!(code, Some(0), "{text}");
    assert!(text.contains("SKIP macos (no host configured)"), "{text}");
    assert!(text.contains("GATE PASS (1 leg passed)"), "{text}");

    // A leg that ran and failed is a failed gate, whether or not another
    // leg passed.
    std::fs::write(scripts.join("test-os-suite.sh"), "exit 1\n").unwrap();
    let (code, text) = run_gate(&[("TEST_OS_MACOS_HOST", "")]);
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("GATE FAILED"), "{text}");
    assert!(!text.contains("GATE INCONCLUSIVE"), "{text}");
}

/// Runs `audit-deps-ignores.sh` on a root holding `config` as
/// `.cargo/audit.toml` (none when `None`), with a `cargo` stand-in that
/// prints `report` and exits `rc`. The run's cargo home holds an
/// `audit.toml` of its own, as a developer's `~/.cargo` can. The stand-in
/// fails the run unless it is handed the root's lockfile and runs in a
/// directory whose `.cargo/audit.toml` is empty (cargo-audit reads that file
/// in place of the cargo home's), so the report it stands for names the
/// ignored advisories too.
fn run_deps_ignores(config: Option<&str>, report: &str, rc: i32) -> (i32, String) {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("root");
    std::fs::create_dir_all(root.join(".cargo")).unwrap();
    std::fs::write(root.join("Cargo.lock"), "version = 4\n").unwrap();
    if let Some(config) = config {
        std::fs::write(root.join(".cargo/audit.toml"), config).unwrap();
    }
    let cargo_home = tmp.path().join("cargo-home");
    std::fs::create_dir_all(&cargo_home).unwrap();
    std::fs::write(
        cargo_home.join("audit.toml"),
        "[advisories]\nignore = [\"RUSTSEC-2026-0194\"]\n",
    )
    .unwrap();
    let stubs = tmp.path().join("stubs");
    std::fs::create_dir_all(&stubs).unwrap();
    std::fs::write(tmp.path().join("report.json"), report).unwrap();
    let lock = root.join("Cargo.lock");
    let cargo = format!(
        "#!/bin/sh\n\
         [ \"$*\" = 'audit --json --file {lock}' ] || {{ echo \"unexpected args: $*\" >&2; exit 9; }}\n\
         [ -f .cargo/audit.toml ] || {{ echo 'ran where the cargo home audit.toml is read' >&2; exit 9; }}\n\
         [ -s .cargo/audit.toml ] && {{ echo 'ran beside an audit.toml that is not empty' >&2; exit 9; }}\n\
         cat '{report}'\n\
         exit {rc}\n",
        lock = lock.display(),
        report = tmp.path().join("report.json").display(),
    );
    for (tool, body) in [
        ("cargo", cargo.as_str()),
        ("cargo-audit", "#!/bin/sh\nexit 0\n"),
    ] {
        let stub = stubs.join(tool);
        std::fs::write(&stub, body).unwrap();
        std::fs::set_permissions(&stub, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
    }
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.claude/scripts/audit-deps-ignores.sh");
    let out = bash()
        .arg(&script)
        .arg(&root)
        .env("CARGO_HOME", &cargo_home)
        .env(
            "PATH",
            format!(
                "{}:{}",
                stubs.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .output()
        .expect("running audit-deps-ignores.sh");
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.code().unwrap_or(-1), text)
}

/// An advisory ignore outlives its reason once the lockfile moves past the
/// advisory: it hides nothing, and would hide the advisory again after an
/// update that took the crate back into the affected range. The check runs
/// cargo-audit away from the config and fails on an ignored id the report no
/// longer names; a run that did not finish is exit 2, never a pass.
#[test]
fn a_stale_advisory_ignore_is_reported() {
    if Command::new("yq").arg("--version").output().is_err()
        || Command::new("jq").arg("--version").output().is_err()
    {
        assert!(
            !anodizer_core::env_source::runs_under_ci(),
            "yq and jq are required under CI"
        );
        eprintln!("yq or jq not on PATH; skipping");
        return;
    }
    let report = |vulns: &[&str], unmaintained: &[&str]| {
        let entry = |id: &&str| format!("{{\"advisory\":{{\"id\":\"{id}\"}}}}");
        format!(
            "{{\"vulnerabilities\":{{\"found\":{},\"list\":[{}]}},\"warnings\":{{\"unmaintained\":[{}]}}}}",
            !vulns.is_empty(),
            vulns.iter().map(entry).collect::<Vec<_>>().join(","),
            unmaintained.iter().map(entry).collect::<Vec<_>>().join(","),
        )
    };
    let config = "[advisories]\nignore = [\"RUSTSEC-2026-0194\", \"RUSTSEC-2026-0195\"]\n";

    let (code, out) = run_deps_ignores(None, &report(&[], &[]), 0);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains("ignores no advisory"), "{out}");

    // Each ignored id named by the report, as a vulnerability (cargo-audit
    // then exits 1 and still prints the report) or as a warning.
    let (code, out) = run_deps_ignores(
        Some(config),
        &report(&["RUSTSEC-2026-0194"], &["RUSTSEC-2026-0195"]),
        1,
    );
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains("every advisory .cargo/audit.toml ignores (2 advisories) still matches"),
        "{out}"
    );

    let (code, out) = run_deps_ignores(
        Some(config),
        &report(&["RUSTSEC-2026-0194"], &["RUSTSEC-2024-0449"]),
        1,
    );
    assert_eq!(code, 1, "{out}");
    assert!(
        out.contains("ignores 1 advisory that no crate version in Cargo.lock matches any more:\n  RUSTSEC-2026-0195\n"),
        "{out}"
    );
    assert!(!out.contains("  RUSTSEC-2026-0194\n"), "{out}");

    let (code, out) = run_deps_ignores(Some(config), &report(&[], &[]), 0);
    assert_eq!(code, 1, "{out}");
    assert!(
        out.contains("ignores 2 advisories that no crate version"),
        "{out}"
    );

    let (code, out) = run_deps_ignores(Some(config), "error: advisory db unreadable\n", 1);
    assert_eq!(code, 2, "{out}");
    assert!(out.contains("cargo audit did not run on"), "{out}");

    let (code, out) = run_deps_ignores(Some("[advisories\n"), &report(&[], &[]), 0);
    assert_eq!(code, 2, "{out}");
    assert!(out.contains("cannot read .cargo/audit.toml"), "{out}");
}

/// The stale-ignore check runs on the real tree after `cargo audit`, in CI's
/// cargo-audit job and in `task audit:deps`, so a stale ignore fails both.
#[test]
fn the_cargo_audit_job_and_task_run_the_stale_ignore_check() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let ci = std::fs::read_to_string(repo.join(".github/workflows/ci.yml")).unwrap();
    let job = ci
        .split("\n  cargo-audit:\n")
        .nth(1)
        .and_then(|rest| rest.split("\n  test:\n").next())
        .expect("ci.yml's cargo-audit job");
    assert!(
        job.contains("run: bash .claude/scripts/audit-deps-ignores.sh"),
        "{job}"
    );
    let tasks = std::fs::read_to_string(repo.join("Taskfile.yml")).unwrap();
    let task = tasks
        .split("\n  audit:deps:\n")
        .nth(1)
        .and_then(|rest| rest.split("\n\n").next())
        .expect("Taskfile's audit:deps task");
    assert!(
        task.contains("- cargo audit\n      - bash .claude/scripts/audit-deps-ignores.sh"),
        "{task}"
    );
}

/// `task check:determinism` runs on a Windows host too: it copies
/// `anodizer.exe` there (`{{exeExt}}`), runs the copy through the literal
/// `./.det-bin/anodizer`, which go-task's shell finds through PATHEXT, and
/// reads jq's answers with `-j`, since jq on Windows ends a line with CRLF
/// and `$(…)` keeps the `\r`.
#[test]
fn the_determinism_task_runs_its_copied_binary_on_every_host() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let taskfile = std::fs::read_to_string(repo.join("Taskfile.yml")).expect("Taskfile.yml");
    let task = taskfile_block(&taskfile, "check:determinism");
    assert!(
        task.contains("/release/anodizer{{exeExt}}\"") && task.contains("cp \"$bin\" .det-bin/"),
        "{task}"
    );
    assert!(
        task.contains("./.det-bin/anodizer check determinism"),
        "{task}"
    );
    assert!(
        task.contains("./.det-bin/anodizer targets --json"),
        "{task}"
    );
    assert_eq!(task.matches("jq -j").count(), 2, "{task}");
    assert!(
        !task.contains("jq -r"),
        "a jq -r answer keeps a CRLF on Windows:\n{task}"
    );
}

/// A pull that fails once would fail the CI run, and a failed CI run starts
/// no release for its commit. The pull task reads the image list the
/// container tests read, tries each image three times with a pause between,
/// and runs as a CI step of its own before the tests and as the first
/// command of the test task.
#[test]
fn the_package_acceptance_job_pulls_the_listed_images_before_the_container_checks() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let list = "crates/stage-nfpm/src/resign/acceptance-images.txt";
    let images = std::fs::read_to_string(repo.join(list)).expect("the image list");
    assert_eq!(images.lines().count(), 4, "{images}");
    let tests =
        std::fs::read_to_string(repo.join("crates/stage-nfpm/src/resign/container_tests.rs"))
            .expect("container_tests.rs");
    assert!(
        tests.contains("include_str!(\"acceptance-images.txt\")"),
        "the container tests read their images from the list"
    );
    for image in images
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|l| l.1)
    {
        assert!(
            !tests.contains(&format!("\"{image}\"")),
            "{image} is named in the tests beside the list"
        );
    }

    let taskfile = std::fs::read_to_string(repo.join("Taskfile.yml")).expect("Taskfile.yml");
    let pull = taskfile_block(&taskfile, "test:package-acceptance:pull");
    for needle in [
        format!("done < {list}"),
        "for try in 1 2 3; do".to_string(),
        "docker pull --quiet \"$image\"".to_string(),
        "|| sleep 15".to_string(),
        "exit 1".to_string(),
    ] {
        assert!(pull.contains(&needle), "no `{needle}` in:\n{pull}");
    }
    let run = taskfile_block(&taskfile, "test:package-acceptance");
    let first = run
        .find("- task: test:package-acceptance:pull")
        .expect("the pull");
    assert!(
        first < run.find("- cargo test").expect("the tests"),
        "{run}"
    );

    let ci = std::fs::read_to_string(repo.join(".github/workflows/ci.yml")).expect("ci.yml");
    let pull_step = ci
        .find("run: task test:package-acceptance:pull")
        .expect("the pull step");
    let test_step = ci
        .find("run: task test:package-acceptance\n")
        .expect("the test step");
    assert!(pull_step < test_step);
}

/// The `run:` script of the resolve-release-target action, run in `repo`
/// against a stand-in `gh` that answers from the files under `gh_dir`:
/// `run-<id>.sha` (the run's head commit), `run-<id>.dist` (how many dist
/// artifacts it holds, none when absent) and `list` (the Release runs,
/// newest first, one `<id> <sha>` per line). Returns the exit code, the
/// `dist_run_id` output and everything printed.
fn resolve_release_target(
    repo: &Path,
    gh_dir: &Path,
    tag: &str,
    dist_run_id: &str,
) -> (i32, String, String) {
    let yq = required_tool("yq");
    let action = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../.github/actions/resolve-release-target/action.yml");
    let script = Command::new(yq)
        .args([".runs.steps[0].run"])
        .arg(&action)
        .output()
        .expect("yq reads the action");
    assert!(script.status.success(), "yq could not read the action");
    let script_path = gh_dir.join("resolve.sh");
    std::fs::write(&script_path, &script.stdout).unwrap();
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &gh_dir.join("gh"),
        "#!/usr/bin/env bash\n\
         d=\"$(dirname \"$0\")\"\n\
         case \"$1 $2\" in\n\
         'run view') cat \"$d/run-$3.sha\" 2>/dev/null ;;\n\
         'run list') cat \"$d/list\" 2>/dev/null ;;\n\
         api\\ *) id=\"${2#*/runs/}\"; id=\"${id%%/*}\"; cat \"$d/run-$id.dist\" 2>/dev/null || echo 0 ;;\n\
         *) echo \"unexpected gh $*\" >&2; exit 1 ;;\n\
         esac\n",
    );
    let output_file = gh_dir.join("github_output");
    std::fs::write(&output_file, "").unwrap();
    let path = format!(
        "{}:{}",
        gh_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = Command::new("bash")
        .arg(&script_path)
        .current_dir(repo)
        .env("PATH", path)
        .env("INPUT_TAG", tag)
        .env("SKIP_DET", "true")
        .env("DIST_RUN_ID_INPUT", dist_run_id)
        .env("ANODIZER_VERSION", "")
        .env("AUTOTAG_SHA", "")
        .env("AUTOTAG_TAGGED", "")
        .env("GITHUB_REPOSITORY", "owner/name")
        .env("GITHUB_OUTPUT", &output_file)
        .output()
        .expect("bash runs the resolve script");
    let printed = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let resolved = std::fs::read_to_string(&output_file)
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix("dist_run_id=").map(str::to_string))
        .unwrap_or_default();
    (out.status.code().unwrap_or(-1), resolved, printed)
}

/// v0.31.0 could not be re-published from its own preserved dist: the run
/// that built it started on the commit before the bump commit the tag names,
/// and the resolver took only a run at the tag's commit, where the only
/// Release runs are the bump commit's own (which builds nothing) and the
/// re-publish dispatches.
#[test]
fn a_tag_is_republished_from_the_run_that_cut_it_and_no_other() {
    let repo = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| -> String {
        let out = anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.args(args)
                    .current_dir(repo.path())
                    .env("GIT_AUTHOR_NAME", "t")
                    .env("GIT_AUTHOR_EMAIL", "t@example.com")
                    .env("GIT_COMMITTER_NAME", "t")
                    .env("GIT_COMMITTER_EMAIL", "t@example.com");
                cmd
            },
            "git",
        );
        assert!(out.status.success(), "git {args:?} failed");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    git(&["init", "-q", "-b", "master"]);
    git(&["commit", "-q", "--allow-empty", "-m", "fix: first"]);
    let first = git(&["rev-parse", "HEAD"]);
    git(&["commit", "-q", "--allow-empty", "-m", "fix: second"]);
    let built = git(&["rev-parse", "HEAD"]);
    git(&["tag", "v0.1.5"]);
    git(&[
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "chore(release): bump workspace → 0.2.0",
    ]);
    let bump = git(&["rev-parse", "HEAD"]);
    git(&["tag", "v0.2.0"]);

    let gh = tempfile::tempdir().unwrap();
    let put = |name: &str, text: &str| std::fs::write(gh.path().join(name), text).unwrap();
    // 10 cut v0.2.0 and holds its dist; 20 is the bump commit's own run and
    // 30 a re-publish dispatch, both at the tag's commit with no dist; 11 is
    // an unrelated commit's run; 12 started where 10 did and holds nothing;
    // 13 holds a dist built one commit before v0.1.5.
    put("run-10.sha", &built);
    put("run-10.dist", "4\n");
    put("run-20.sha", &bump);
    put("run-30.sha", &bump);
    put("run-11.sha", "0000000000000000000000000000000000000000\n");
    put("run-11.dist", "4\n");
    put("run-12.sha", &built);
    put("run-13.sha", &first);
    put("run-13.dist", "4\n");
    put(
        "list",
        &format!("30 {bump}\n20 {bump}\n10 {built}\n13 {first}\n"),
    );

    let (code, id, out) = resolve_release_target(repo.path(), gh.path(), "v0.2.0", "10");
    assert_eq!(
        (code, id.as_str()),
        (0, "10"),
        "the run that cut the tag: {out}"
    );

    let (code, id, out) = resolve_release_target(repo.path(), gh.path(), "v0.2.0", "");
    assert_eq!(
        (code, id.as_str()),
        (0, "10"),
        "with no run named, the newest run that built the tag and holds a dist: {out}"
    );

    let (code, _, out) = resolve_release_target(repo.path(), gh.path(), "v0.2.0", "11");
    assert_eq!(code, 1, "a run of another commit is refused: {out}");
    assert!(out.contains("dist-run-id 11 built sha"), "{out}");

    let (code, _, out) = resolve_release_target(repo.path(), gh.path(), "v0.2.0", "12");
    assert_eq!(code, 1, "a run holding no dist is refused: {out}");
    assert!(
        out.contains("dist-run-id 12 holds no dist-* artifact"),
        "{out}"
    );

    // A tag on an ordinary commit takes only a run at that commit: the parent
    // is read for the tool's own bump commit alone.
    let (code, _, out) = resolve_release_target(repo.path(), gh.path(), "v0.1.5", "13");
    assert_eq!(
        code, 1,
        "the parent of an ordinary commit built another tree: {out}"
    );
    assert!(out.contains("dist-run-id 13 built sha"), "{out}");

    let (code, id, out) = resolve_release_target(repo.path(), gh.path(), "v0.1.5", "");
    assert_eq!(
        (code, id.as_str()),
        (0, "10"),
        "run 10 started at v0.1.5's own commit, and 13 one commit before it: {out}"
    );

    // With only the runs that build nothing listed, nothing is reused.
    put("list", &format!("30 {bump}\n20 {bump}\n"));
    let (code, _, out) = resolve_release_target(repo.path(), gh.path(), "v0.2.0", "");
    assert_eq!(code, 1, "no listed run kept a dist of v0.2.0: {out}");
    assert!(
        out.contains("no prior Release run holding a dist-* artifact"),
        "{out}"
    );
}
