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
/// the second scan cannot see, so the first scan refuses the tree by name. A
/// loopback default needs no row, and a URL written in prose is not a
/// declaration.
#[test]
fn an_unregistered_default_host_constant_stops_the_audit() {
    let dir = live_host_tree(true);
    let (code, out) = run_audit("audit-test-live-host.sh", dir.path());

    assert_eq!(code, 1, "{out}");
    assert!(out.contains("DEMO_PUSH_SOURCE"), "{out}");
    assert!(!out.contains("DEMO_LOCAL_SOURCE"), "{out}");
    assert!(!out.contains("DEMO_DOC_SOURCE"), "{out}");
    assert!(!out.contains("COMMUNITY_PUSH_SOURCE"), "{out}");
}

/// A test proves it stays local by naming a loopback endpoint in its own body
/// or in a same-file fixture helper it calls, or by stating in a comment what
/// else keeps the run offline. A marker spelled inside a string literal is
/// code and proves nothing; and a helper that is not itself
/// a `#[test]` never runs on its own.
#[test]
fn a_test_reaching_a_registry_is_reported_and_a_bounded_one_is_not() {
    let dir = live_host_tree(false);
    let (code, out) = run_audit("audit-test-live-host.sh", dir.path());

    let (forged_line, _) = at(LIVE_HOST_TESTS_RS, "fn a_forged_marker_in_a_string_literal");
    let (unbounded_line, _) = at(LIVE_HOST_TESTS_RS, "fn nothing_bounds_the_endpoint_here");
    assert_eq!(
        hits(&out),
        vec![
            format!(
                "crates/demo/src/tests.rs:{forged_line}: a_forged_marker_in_a_string_literal_bounds_nothing"
            ),
            format!("crates/demo/src/tests.rs:{unbounded_line}: nothing_bounds_the_endpoint_here"),
        ],
        "{out}"
    );
    assert_eq!(code, 1, "{out}");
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
";
    let portable = "\
# grep -oP in a comment is prose
rate=$(awk 'match($0, /line-rate=\"[^\"]*\"/) { print substr($0, RSTART + 11, RLENGTH - 12); exit }' f.xml)
sed -i.bak 's/a/b/' f
sed -e 's/a/b/' -e 's/c/d/' f | tr ',' '\\n'
grep -E 'x|y' f
size=$(stat -c %s f)  # portable-ok: this line runs only on Linux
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
/// its file does not declare, a test binary that is not executable, and a
/// binary that cannot list its tests.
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
        32,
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

/// Words that only prefix another command, so the command word is the next one
/// along. Matched on the BASENAME, the same half of the word the awk names are
/// matched on, so `/usr/bin/env awk` peels exactly as `env awk` does.
const COMMAND_WRAPPERS: &[&str] = &[
    "command", "exec", "env", "xargs", "nice", "time", "sudo", "busybox", "toybox",
];

/// Reserved words that introduce a command and are not one themselves.
const RESERVED_WORDS: &[&str] = &[
    "if", "then", "elif", "else", "while", "until", "do", "coproc", "{", "}", "!",
];

/// Builtins that answer whether a program EXISTS. The word after one is the
/// name being asked about; nothing runs it.
const PROBES: &[&str] = &["type", "hash", "which"];

/// `find` options whose argument is a whole command line, so a command
/// position opens after one.
const EXEC_OPTIONS: &[&str] = &["-exec", "-execdir", "-ok", "-okdir"];

/// Every basename that runs an awk program.
const AWK_NAMES: &[&str] = &["awk", "gawk", "mawk", "nawk"];

/// The last `/`-separated component of `word`.
fn basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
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

/// Whether `word` is a redirection (`2>/dev/null`, `&>`, `>>`, `<<<`) and, if
/// so, whether its target is attached to it. A redirection precedes the
/// command word exactly as an option does; a detached target is the word after.
fn redirection(word: &str) -> Option<bool> {
    let rest = word.trim_start_matches(|c: char| c.is_ascii_digit());
    let rest = rest.strip_prefix('&').unwrap_or(rest);
    let target = rest.trim_start_matches(['<', '>', '&']);
    (target.len() < rest.len()).then_some(!target.is_empty())
}

/// The command word `segment` starts, as `(word, basename)`. A leading `\`,
/// `VAR=value` assignments, redirections, option words and their numeric
/// arguments, reserved words and the wrappers above are peeled off first, so
/// `exec /usr/bin/gawk -f x` answers `("/usr/bin/gawk", "gawk")` and
/// `${AWK} -f x` answers itself twice. `None` when the segment runs nothing —
/// it starts no command, or it only asks whether a program exists.
fn command_word(segment: &str) -> Option<(&str, &str)> {
    let words: Vec<&str> = segment.split_whitespace().collect();
    let mut i = 0;
    while i < words.len() {
        let word = words[i].trim_start_matches('\\');
        let base = basename(word);
        if base == "command" && matches!(words.get(i + 1), Some(&"-v" | &"-V")) {
            return None;
        }
        if PROBES.contains(&base) {
            return None;
        }
        if let Some(target_attached) = redirection(word) {
            i += if target_attached { 1 } else { 2 };
            continue;
        }
        if base == "case" {
            // Every command position inside a `case` opens after a `)` pattern,
            // which the trailing-`)` rule below peels; the `case <subject> in`
            // header runs nothing itself. On one line the header is not its own
            // segment, so it has to be peeled here or the `case` word answers.
            i += words[i..]
                .iter()
                .position(|w| *w == "in")
                .map_or(words.len(), |p| p + 1);
            continue;
        }
        if word.is_empty()
            || word.starts_with('-')
            || word.chars().all(|c| c.is_ascii_digit())
            || RESERVED_WORDS.contains(&word)
            || is_assignment(word)
            || COMMAND_WRAPPERS.contains(&base)
            // A `case` branch's pattern. An unmatched `)` reaches a segment
            // only there: everywhere else it closes a context and separates.
            || word.ends_with(')')
        {
            i += 1;
            continue;
        }
        return Some((word, base));
    }
    None
}

/// One command position: where it starts, its text, and the two facts about
/// what preceded it that the classifier needs.
struct Segment {
    line: usize,
    text: String,
    /// Inside a `$(…)`, `<(…)` or `>(…)`. A collection run from there feeds a
    /// verdict without the shared collector's status handling.
    substituted: bool,
    /// Reached through `||`, so a `true` here swallows the failure before it.
    after_or: bool,
}

/// Why the command `segment` starts may not stand in an `audit-*.sh`, or
/// `None`. `eval` and a command word that is a variable expansion are refused
/// outright: an audit script has no business with either, and both put a
/// program the check cannot read into command position.
fn forbidden_word(segment: &Segment) -> Option<String> {
    let mut rest = segment.text.as_str();
    // `find … -exec awk … {} +` runs awk as surely as a pipeline does — but
    // only inside a `find` command line. Quoting is erased when a segment is
    // built, so anywhere else the same word is a pattern or a literal argument
    // (`grep -rn -- '-exec awk' …` names one, it does not run one).
    let in_find = command_word(rest).is_some_and(|(_, base)| base == "find");
    loop {
        if let Some(why) = forbidden_at(rest, segment) {
            return Some(why);
        }
        if !in_find {
            return None;
        }
        let mut words = rest.split_whitespace();
        let opened = words.find(|w| EXEC_OPTIONS.contains(w))?;
        let offset = rest.find(opened)? + opened.len();
        rest = &rest[offset..];
    }
}

/// The classifier one command position at a time.
fn forbidden_at(text: &str, segment: &Segment) -> Option<String> {
    let (word, base) = command_word(text)?;
    if word.starts_with('$') && word.len() > 1 {
        return Some(format!("a variable in command position (`{word}`)"));
    }
    if base == "eval" {
        return Some("eval".to_string());
    }
    if AWK_NAMES.contains(&base) {
        return Some(format!("awk invoked directly (`{word}`)"));
    }
    if segment.after_or && base == "true" {
        return Some("a swallowed failure (`|| true`)".to_string());
    }
    if segment.substituted && base == "grep" {
        return Some(format!("a collection outside collect_files (`{word}`)"));
    }
    None
}

/// The first reason any command in `body` may not stand in an `audit-*.sh`.
fn forbidden_command(body: &str) -> Option<String> {
    command_segments(body).iter().find_map(forbidden_word)
}

/// Accumulates one command position at a time.
#[derive(Default)]
struct SegmentSink {
    segments: Vec<Segment>,
    current: String,
    /// Any of the segment being accumulated was the interior of a `[[ … ]]`
    /// test, which is not a command list.
    test_expr: bool,
    after_or: bool,
    /// The enclosing segment of each open `$(…)`, `<(…)`, `>(…)` or backtick
    /// substitution: its text,
    /// `test_expr`, `after_or` and whether it was inside a `[[ … ]]`.
    enclosing: Vec<(String, bool, bool, bool)>,
}

impl SegmentSink {
    /// Close the segment at `line` and open the next one.
    fn take(&mut self, line: usize, substituted: bool, next_after_or: bool) {
        let text = std::mem::take(&mut self.current);
        if !self.test_expr {
            self.segments.push(Segment {
                line,
                text,
                substituted,
                after_or: self.after_or,
            });
        }
        self.test_expr = false;
        self.after_or = next_after_or;
    }

    /// Set the enclosing segment aside while a substitution opens a command
    /// position of its own.
    fn open_substitution(&mut self, in_test_expr: bool) {
        let text = std::mem::take(&mut self.current);
        self.enclosing
            .push((text, self.test_expr, self.after_or, in_test_expr));
        self.test_expr = false;
        self.after_or = false;
    }

    /// Close the substitution's segment at `line` and resume the enclosing
    /// one, so `x="$(f)$y"` stays one word and `$y` is no command. Returns
    /// whether the enclosing segment was inside a `[[ … ]]`.
    fn close_substitution(&mut self, line: usize) -> bool {
        self.take(line, true, false);
        let (text, test_expr, after_or, in_test_expr) = self.enclosing.pop().unwrap_or_default();
        self.current = text;
        self.test_expr = test_expr;
        self.after_or = after_or;
        in_test_expr
    }
}

/// Every command position in `body`. A command starts at a line, or after an
/// unquoted `|`, `;` or `&`, a subshell's `(`, or the opening of a `$(`,
/// `<(`, `>(` or backtick substitution, inside double quotes too, so
/// `x="$(gawk …)"`, ``x="`awk …`"``, `… | mawk …`, `mapfile -t f < <(awk …)`
/// and `exec awk …` all start one. The `)` or backtick closing a substitution
/// goes back to the command around it, so `x="$(f)$y"` is one word. A line
/// break inside a substitution or a subshell ends a command as it does
/// outside one. Quoted text separates nothing. What is NOT a command never
/// reaches the classifier: a heredoc body (an awk program is full of `$0`), a
/// comment, `((…))` and `$((…))` arithmetic (a substitution inside it is
/// still read), the words of an `arr=(…)` assignment, and the interior of a
/// `[[ … ]]` test, whose `||` joins conditions. A `$((` with no `))` on its
/// line is `$( (`, a substitution running a subshell, as bash reads it. A
/// `\`` inside a backtick substitution opens a nested one. A `\`-continued
/// line carries its command word forward.
fn command_segments(body: &str) -> Vec<Segment> {
    #[derive(PartialEq)]
    enum Quote {
        Bare,
        Single,
        Double,
        /// The interior of a backtick substitution, a command context closed
        /// by the next backtick, or by the next `\``` when it was opened by
        /// one inside another backtick substitution (`nested`).
        Backtick {
            nested: bool,
        },
        /// The interior of `((…))` or `$((…))`, holding `depth` open
        /// parentheses of its own. Nothing in it is a command, but a `$(…)`
        /// or a backtick substitution in it runs one.
        Arithmetic {
            depth: usize,
        },
        /// The words of an array assignment, `arr=(…)`, which run across
        /// lines and are no commands.
        Array,
    }

    let mut sink = SegmentSink::default();
    let mut stack = vec![Quote::Bare];
    // Aligned with `stack`: whether each open context is a substitution.
    let mut substituted = vec![false];
    let mut heredoc: Option<String> = None;
    let mut continued;
    let mut in_test_expr = false;

    for (index, line) in body.lines().enumerate() {
        if let Some(delimiter) = &heredoc {
            if line.trim() == delimiter.as_str() {
                heredoc = None;
            }
            continue;
        }
        continued = false;
        let chars: Vec<char> = line.chars().collect();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            let inside = substituted.iter().any(|&s| s);
            if stack.last() == Some(&Quote::Single) {
                // A quoted word still contributes its characters: `'awk' -f x`
                // runs awk exactly as `awk -f x` does.
                if c == '\'' {
                    stack.pop();
                    substituted.pop();
                } else {
                    sink.current.push(c);
                }
                i += 1;
                continue;
            }
            if let Some(Quote::Arithmetic { depth }) = stack.last_mut() {
                let opens_substitution = (c == '$' && chars.get(i + 1) == Some(&'(')) || c == '`';
                if !opens_substitution {
                    match c {
                        '(' => *depth += 1,
                        ')' if *depth > 0 => *depth -= 1,
                        ')' if chars.get(i + 1) == Some(&')') => {
                            stack.pop();
                            substituted.pop();
                            i += 1;
                        }
                        _ => {}
                    }
                    i += 1;
                    continue;
                }
            }
            sink.test_expr |= in_test_expr;
            let double = stack.last() == Some(&Quote::Double);
            let backtick = stack.last() == Some(&Quote::Backtick { nested: false });
            if c == '\\' && chars.get(i + 1) == Some(&'`') && backtick {
                // Inside a backtick substitution, `\`` opens one more.
                stack.push(Quote::Backtick { nested: true });
                substituted.push(true);
                sink.open_substitution(in_test_expr);
                in_test_expr = false;
                i += 2;
            } else if c == '\\'
                && chars.get(i + 1) == Some(&'`')
                && stack.last() == Some(&Quote::Backtick { nested: true })
            {
                stack.pop();
                substituted.pop();
                in_test_expr = sink.close_substitution(index + 1);
                i += 2;
            } else if c == '\\' {
                match chars.get(i + 1) {
                    Some(&escaped) => sink.current.push(escaped),
                    None => continued = true,
                }
                i += 2;
            } else if c == '"' {
                if double {
                    stack.pop();
                    substituted.pop();
                } else {
                    stack.push(Quote::Double);
                    substituted.push(false);
                }
                i += 1;
            } else if c == '$'
                && chars.get(i + 1) == Some(&'(')
                && chars.get(i + 2) == Some(&'(')
                && arithmetic_closes(&chars, i + 1)
            {
                // `$((…))` is arithmetic, part of the word around it. With no
                // `))` to close it on the line, bash reads `$( (…` instead: a
                // substitution whose command is a subshell.
                stack.push(Quote::Arithmetic { depth: 0 });
                substituted.push(false);
                i += 3;
            } else if c == '`' {
                // A backtick opens a substitution, inside double quotes too,
                // and the next one closes it.
                if backtick {
                    stack.pop();
                    substituted.pop();
                    in_test_expr = sink.close_substitution(index + 1);
                } else {
                    stack.push(Quote::Backtick { nested: false });
                    substituted.push(true);
                    sink.open_substitution(in_test_expr);
                    in_test_expr = false;
                }
                i += 1;
            } else if c == '$' && chars.get(i + 1) == Some(&'(') {
                // Command substitution opens a command position even inside a
                // double-quoted word.
                stack.push(Quote::Bare);
                substituted.push(true);
                sink.open_substitution(in_test_expr);
                in_test_expr = false;
                i += 2;
            } else if !double && matches!(c, '<' | '>') && chars.get(i + 1) == Some(&'(') {
                stack.push(Quote::Bare);
                substituted.push(true);
                sink.open_substitution(in_test_expr);
                in_test_expr = false;
                i += 2;
            } else if double {
                sink.current.push(c);
                i += 1;
            } else if c == '\'' {
                stack.push(Quote::Single);
                substituted.push(false);
                i += 1;
            } else if c == '#' && (i == 0 || chars[i - 1].is_whitespace()) {
                break;
            } else if c == '(' && chars.get(i + 1) == Some(&'(') && arithmetic_closes(&chars, i) {
                stack.push(Quote::Arithmetic { depth: 0 });
                substituted.push(false);
                sink.current.clear();
                i += 2;
            } else if c == '(' && sink.current.ends_with('=') {
                // `arr=(…)` and `arr+=(…)`: words, across lines too.
                stack.push(Quote::Array);
                substituted.push(false);
                sink.current.push(c);
                i += 1;
            } else if c == ')' && stack.last() == Some(&Quote::Array) {
                stack.pop();
                substituted.pop();
                sink.current.push(c);
                i += 1;
            } else if c == '(' && sink.current.trim().is_empty() {
                // A subshell. The `(` of `arr+=(…)` or a `case` pattern is no subshell:
                // only at a command position is the parenthesis itself one.
                stack.push(Quote::Bare);
                substituted.push(false);
                sink.take(index + 1, inside, false);
                i += 1;
            } else if c == ')' && stack.len() > 1 && stack.last() == Some(&Quote::Bare) {
                stack.pop();
                if substituted.pop() == Some(true) {
                    in_test_expr = sink.close_substitution(index + 1);
                } else {
                    sink.take(index + 1, inside, false);
                }
                i += 1;
            } else if matches!(c, '|' | '&') && chars.get(i + 1) == Some(&c) {
                sink.take(index + 1, inside, c == '|');
                i += 2;
            } else if matches!(c, '|' | ';' | '&') {
                sink.take(index + 1, inside, false);
                i += 1;
            } else {
                sink.current.push(c);
                if c == '[' && sink.current.ends_with("[[") {
                    in_test_expr = true;
                } else if c == ']' && sink.current.ends_with("]]") {
                    in_test_expr = false;
                }
                i += 1;
            }
        }
        // A newline ends a command in a command context (the top level, a
        // substitution or a subshell) outside a `\` continuation; inside
        // quotes the next line is more of the same word.
        if !continued && matches!(stack.last(), Some(Quote::Bare | Quote::Backtick { .. })) {
            let inside = substituted.iter().any(|&s| s);
            // A line ending on `||` leaves nothing between it and the newline,
            // so the link to the next command survives the line break.
            let carry = sink.current.trim().is_empty() && sink.after_or;
            sink.take(index + 1, inside, carry);
            in_test_expr = false;
        }
        heredoc = heredoc_delimiter(line).map(str::to_string);
    }
    sink.segments
}

/// Whether the `((` at `open` is closed by a `))` on the same line, counting
/// the parentheses opened in between. A lone `)` at its own level first means
/// the `((` was two parentheses, a subshell's or a substitution's.
fn arithmetic_closes(chars: &[char], open: usize) -> bool {
    let mut depth = 0usize;
    let mut i = open + 2;
    while i < chars.len() {
        match chars[i] {
            '(' => depth += 1,
            ')' if depth > 0 => depth -= 1,
            ')' => return chars.get(i + 1) == Some(&')'),
            _ => {}
        }
        i += 1;
    }
    false
}

/// The delimiter of the heredoc `line` opens, if it opens one. `<<<` is a
/// here-string and carries no delimiter.
fn heredoc_delimiter(line: &str) -> Option<&str> {
    let mut rest = line;
    while let Some(start) = rest.find("<<") {
        let after = &rest[start + 2..];
        if let Some(here_string) = after.strip_prefix('<') {
            rest = here_string;
            continue;
        }
        let after = after.strip_prefix('-').unwrap_or(after).trim_start();
        let (quote, word) = match after.chars().next() {
            Some(q @ ('\'' | '"')) => (Some(q), &after[1..]),
            _ => (None, after),
        };
        let end = match quote {
            Some(q) => word.find(q),
            None => Some(
                word.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(word.len()),
            ),
        };
        match end {
            Some(0) | None => rest = after,
            Some(end) => return Some(&word[..end]),
        }
    }
    None
}

/// A scan that could not run must not read as a clean scan, and two shared
/// helpers decide that: `lib/scan.sh`'s `run_scanner` captures awk's stdout,
/// leaves awk's stderr visible and exits 2 on any non-zero awk status, and its
/// `collect_files` does the same for the grep that feeds it. A bare
/// `var="$(awk …)"` under `set -e` instead exits 1 — the repo's
/// "violations found" code — with an empty findings block, and a
/// `grep … 2>/dev/null || true` collection hands the scanner an empty file
/// list, so a grep that never ran reads as a clean tree. The check is textual
/// so a script added tomorrow with either shape is caught before
/// it ever runs.
#[test]
fn every_awk_invocation_goes_through_the_shared_runner() {
    let mut forbidden = Vec::new();
    let mut scanners = 0usize;
    for script in audit_scripts() {
        let name = script.file_name().expect("file name").to_string_lossy();
        let body = std::fs::read_to_string(&script).expect("script body");
        for segment in command_segments(&body) {
            if let Some(why) = forbidden_word(&segment) {
                forbidden.push(format!(
                    "{name}:{}: {why}: {}",
                    segment.line,
                    segment.text.trim()
                ));
            }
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

/// The spellings the runner check has to recognise. Each ran awk while the
/// check matched only the literal first word `awk`, so each is named here and
/// none is left to a reading of `command_word`. The allowed column is the
/// other half of the same rule: an `awk` in prose, a `.awk` path handed to
/// `run_scanner`, and a `grep`/`sed` command line stay legal.
#[test]
fn the_runner_check_recognises_every_awk_spelling() {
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
        "x=$((cd d; awk -f p f) )",
        "x=`echo \\`awk -f p f\\``",
    ] {
        assert!(
            forbidden_command(line).is_some(),
            "the runner check must reject: {line}"
        );
    }

    for line in [
        "# awk is named in this comment",
        "run_scanner violations -f \"$LIB_DIR/rust-lex.awk\" -f - \"${FILES[@]}\"",
        "collect_files FILES -rlE --include='*.rs' -- 'x' crates",
        "grep -qE -- \"task: ${target}\" <<< \"$combined\"",
        "LIB_DIR=\"$(cd \"$(dirname \"${BASH_SOURCE[0]}\")\" && pwd)/lib\"",
        "done <<< \"$mod_decls\"",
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
    ] {
        assert!(
            forbidden_command(line).is_none(),
            "the runner check must accept {line}, got {:?}",
            forbidden_command(line)
        );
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
        ".claude/scripts/test-os-suite.sh",
        "Taskfile.yml",
    ] {
        let to = dir.path().join(rel);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::copy(repo.join(rel), &to).unwrap_or_else(|e| panic!("copy {rel}: {e}"));
    }
    dir
}

/// A publish-oidc.yml job that declares no `timeout-minutes` runs under
/// GitHub's 360-minute default, which no waiter covers; the audit names the
/// job and does not read the missing value as 0.
#[test]
fn lockstep_audit_fails_a_publish_oidc_job_without_a_timeout() {
    if Command::new("yq").arg("--version").output().is_err() {
        eprintln!("yq not on PATH; skipping");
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

/// release.yml and nightly.yml share one concurrency group so a nightly
/// publish never runs beside a release. The run CI starts for the version-bump
/// commit goes to a group of its own: inside the shared one it waits as the
/// pending run, a nightly cancels it, and the cancelled run turns the README
/// Release badge red. The audit holds both halves.
#[test]
fn lockstep_audit_holds_the_release_nightly_mutex_and_the_bump_commit_group() {
    if Command::new("yq").arg("--version").output().is_err() {
        eprintln!("yq not on PATH; skipping");
        return;
    }
    let root = lockstep_root();
    let (code, output) = run_audit("audit-workflow-lockstep.sh", root.path());
    assert_eq!(code, 0, "the unaltered copy must pass:\n{output}");

    let nightly = root.path().join(".github/workflows/nightly.yml");
    let original_nightly = std::fs::read_to_string(&nightly).unwrap();
    let shared = "group: release-${{ github.repository }}";
    assert!(
        original_nightly.contains(shared),
        "nightly.yml no longer spells {shared}"
    );
    std::fs::write(
        &nightly,
        original_nightly.replace(shared, "group: nightly-${{ github.repository }}"),
    )
    .unwrap();
    let (code, output) = run_audit("audit-workflow-lockstep.sh", root.path());
    assert_eq!(code, 1, "{output}");
    assert!(output.contains("mutex drift"), "{output}");
    assert!(!output.contains("bump-commit displacement"), "{output}");
    std::fs::write(&nightly, &original_nightly).unwrap();

    let release = root.path().join(".github/workflows/release.yml");
    let text = std::fs::read_to_string(&release).unwrap();
    let start = text
        .find("  group: >-\n")
        .expect("release.yml folded group");
    let end = start
        + text[start..]
            .find("  cancel-in-progress:")
            .expect("cancel-in-progress after the group");
    let reverted = format!("{}  {shared}\n{}", &text[..start], &text[end..]);
    std::fs::write(&release, reverted).unwrap();
    let (code, output) = run_audit("audit-workflow-lockstep.sh", root.path());
    assert_eq!(code, 1, "{output}");
    assert!(
        output.contains("bump-commit displacement"),
        "a release group without the bump-commit branch must be reported:\n{output}"
    );
    assert!(!output.contains("mutex drift"), "{output}");

    let bump = "${{ startsWith(";
    assert!(text.contains(bump), "release.yml no longer spells {bump}");
    std::fs::write(&release, text.replacen(bump, "${{ !startsWith(", 1)).unwrap();
    let (code, output) = run_audit("audit-workflow-lockstep.sh", root.path());
    assert_eq!(code, 1, "{output}");
    assert!(
        output.contains("bump-commit displacement"),
        "an inverted bump-commit condition must be reported:\n{output}"
    );
    assert!(!output.contains("mutex drift"), "{output}");

    // A line break after each comma and spaces inside the parentheses: a
    // literal block keeps the newlines in the rendered group.
    let reflowed = format!(
        "{}  group: |-\n    ${{{{ startsWith( github.event.workflow_run.head_commit.message,\n      'chore(release): bump' )\n    &&  format( 'release-bump-{{0}}',\n      github.run_id ) ||\n    format( 'release-{{0}}',\n      github.repository ) }}}}\n{}",
        &text[..start],
        &text[end..]
    );
    std::fs::write(&release, reflowed).unwrap();
    let (code, output) = run_audit("audit-workflow-lockstep.sh", root.path());
    assert_eq!(code, 0, "a reflowed release group must pass:\n{output}");
    std::fs::write(&release, &text).unwrap();

    std::fs::write(
        &nightly,
        original_nightly.replace(
            shared,
            "group: ${{ format('release-{0}', github.repository) }}",
        ),
    )
    .unwrap();
    let (code, output) = run_audit("audit-workflow-lockstep.sh", root.path());
    assert_eq!(
        code, 0,
        "a nightly group spelled with format renders the same name:\n{output}"
    );

    std::fs::write(
        &nightly,
        original_nightly.replace(shared, "group: Release-${{ github.repository }}"),
    )
    .unwrap();
    let (code, output) = run_audit("audit-workflow-lockstep.sh", root.path());
    assert_eq!(
        code, 0,
        "a nightly group differing only in case is the same group:\n{output}"
    );

    std::fs::write(
        &nightly,
        original_nightly.replace(shared, "group: release-${{ GitHub.Repository }}"),
    )
    .unwrap();
    let (code, output) = run_audit("audit-workflow-lockstep.sh", root.path());
    assert_eq!(
        code, 0,
        "context names are looked up in any case:\n{output}"
    );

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
        std::fs::write(
            &nightly,
            original_nightly.replace(shared, &format!("group: {group}")),
        )
        .unwrap();
        let (code, output) = run_audit("audit-workflow-lockstep.sh", root.path());
        assert_eq!(code, 1, "nightly group {group}:\n{output}");
        assert!(output.contains("mutex drift"), "{group}:\n{output}");
        assert_eq!(
            output.contains("cannot read"),
            unreadable,
            "{group}:\n{output}"
        );
        assert!(
            !output.contains("bump-commit displacement"),
            "{group}:\n{output}"
        );
    }
    std::fs::write(&nightly, &original_nightly).unwrap();

    let with_release_group = |group: &str| {
        std::fs::write(
            &release,
            format!(
                "{}  group: >-\n    {group}\n{}",
                &text[..start],
                &text[end..]
            ),
        )
        .unwrap();
        run_audit("audit-workflow-lockstep.sh", root.path())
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
        let (code, output) = with_release_group(&group);
        assert_eq!(code, 0, "release group {group} must pass:\n{output}");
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
        format!("${{{{ ({condition}) && ({arms}) }}}}"),
    ] {
        let (code, output) = with_release_group(&group);
        assert_eq!(code, 1, "{group}:\n{output}");
        assert!(
            output.contains("bump-commit displacement"),
            "{group}:\n{output}"
        );
        assert!(!output.contains("mutex drift"), "{group}:\n{output}");
    }

    // A second expression in front is part of the shared name, which the
    // audit cannot read; the condition does not run across it.
    let (code, output) = with_release_group(&format!(
        "${{{{ inputs.a }}}}-${{{{ {condition} && {arms} }}}}"
    ));
    assert_eq!(code, 1, "{output}");
    assert!(output.contains("mutex drift: cannot read"), "{output}");
    assert!(!output.contains("bump-commit displacement"), "{output}");

    // Text before the expression changes the shared name; the run on the
    // bump commit still gets a group of its own.
    let (code, output) = with_release_group(&format!("x-${{{{ {condition} && {arms} }}}}"));
    assert_eq!(code, 1, "{output}");
    assert!(output.contains("mutex drift"), "{output}");
    assert!(output.contains("[x-release-<repo>]"), "{output}");
    assert!(!output.contains("bump-commit displacement"), "{output}");

    let (code, output) = with_release_group("${{ inputs.group }}");
    assert_eq!(code, 1, "{output}");
    assert!(output.contains("mutex drift: cannot read"), "{output}");
    assert!(!output.contains("bump-commit displacement"), "{output}");
    std::fs::write(&release, &text).unwrap();
}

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
