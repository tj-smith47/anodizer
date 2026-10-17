use super::*;

/// [`partition_sources`] is the only directory walk that picks Rust files
/// out of a tree. A second one drifts from it unnoticed: a rule taught to
/// one directory read and not the other reports on code the scanners
/// skip, or skips code they report on, and two such copies had already drifted before
/// this guard existed. Any function that both reads a directory and tests
/// for the Rust file extension fails here until it goes through this module.
/// Whether a function body is a Rust-source directory walk: it reads a
/// directory AND either tests for the extension or feeds what it read to
/// one of this module's scanners. Both extension spellings count — an
/// `extension() == "rs"` compare and a `ends_with(".rs")` one — because a
/// detector that knows only the first is blind to the second, which
/// contains no `"rs"` token at all. The scanner-call clause is what sees
/// a test listing `crates/` itself and handing each `src/` to
/// [`rust_sources`]: five of those had accumulated, and none of them
/// names a file extension.
fn is_rust_source_walk(body: &str) -> bool {
    body.contains("read_dir(")
        && (body.contains("\"rs\"")
            || body.contains("\".rs\"")
            || body.contains("rust_sources(")
            || body.contains("test_sources("))
}

/// `without_comments` leaves out nested block comments and line
/// comments and keeps string, raw string and char literals as written.
#[test]
fn comments_are_left_out_and_literals_kept() {
    assert_eq!(
        without_comments("a // b\nc /* d /* e */ f */ g '\"' '\\'' \"// h\" r#\"/* i\"# j"),
        "a \nc   g '\"' '\\'' \"// h\" r#\"/* i\"# j"
    );
}

/// A byte raw string (`br"…"`, `br#"…"#`) is read as a raw string: a
/// `\` in it escapes nothing and a `/*` in it opens no comment.
#[test]
fn a_byte_raw_string_is_kept_whole() {
    assert_eq!(
        without_comments("a br#\"/* i\"# b br\"\\\" // c\nd"),
        "a br#\"/* i\"# b br\"\\\" \nd"
    );
}

/// A C-string raw literal (`cr"…"`, `cr#"…"#`) is a raw string too: its
/// `\` escapes nothing, so a `//` after `cr"\"` is a comment.
#[test]
fn a_c_string_raw_literal_is_kept_whole() {
    assert_eq!(
        without_comments("a cr#\"/* i\"# b cr\"\\\" // c\nd"),
        "a cr#\"/* i\"# b cr\"\\\" \nd"
    );
}

/// Every literal is emptied to its delimiters, and a comment is still
/// left out.
#[test]
fn a_literal_is_emptied_to_its_delimiters() {
    assert_eq!(
        without_comments_or_literals(
            "#[a(reason = \"x ] \\\" y\")] b r#\"c \"]\"# d br\"e\" '\\'' 'f' // g\nh"
        ),
        "#[a(reason = \"\")] b r#\"\"# d br\"\" '' '' \nh"
    );
}

/// `literal_spans` names each string, raw string and character literal
/// whole, its prefix included: an escaped `\"`, a `"` inside a raw string
/// or a `'"'` closes none, and a `"` inside a comment opens none.
#[test]
fn every_literal_is_spanned_and_a_quote_in_a_comment_opens_none() {
    let body = "a \"b\\\"c\" r#\"d \" e\"# '\"' // \"f\n/* \" */ br\"g\" b'h' 'i' x";
    let spans: Vec<&str> = literal_spans(body).into_iter().map(|r| &body[r]).collect();
    assert_eq!(
        spans,
        vec![
            "\"b\\\"c\"",
            "r#\"d \" e\"#",
            "'\"'",
            "br\"g\"",
            "'h'",
            "'i'"
        ]
    );
    let multibyte = "\u{2026} \"\u{2192}\" x";
    assert_eq!(
        literal_spans(multibyte)
            .into_iter()
            .map(|r| &multibyte[r])
            .collect::<Vec<_>>(),
        vec!["\"\u{2192}\""]
    );
}

/// The renderer internals a documented-render test needs are re-exported
/// only under the `test-helpers` feature. Ungated they are permanent
/// public API of a consumer-facing library, and un-promising them later is
/// a breaking change — the cheaper direction is not to promise them.
#[test]
fn the_renderer_internals_are_re_exported_only_under_the_test_feature() {
    let mod_rs = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/log/mod.rs");
    let text = std::fs::read_to_string(&mod_rs).expect("readable log module");
    // Read the whole `pub use` statement: rustfmt
    // wraps a long re-export list across lines, and a line-anchored check
    // then sees a `pub use render::{` carrying none of the names.
    for (idx, _) in text.match_indices("pub use render::{") {
        let end = text[idx..].find("};").expect("a terminated re-export") + idx;
        let statement = &text[idx..end];
        // Only the attribute/doc run directly above the statement gates
        // it. Stopping at the first blank line instead would find a
        // neighbouring re-export's `cfg` and call every statement gated.
        let gated = text[..idx]
            .lines()
            .rev()
            .take_while(|l| {
                let t = l.trim_start();
                t.starts_with("#[") || t.starts_with("//")
            })
            .any(|l| l.contains("cfg(feature = \"test-helpers\")"));
        for name in ["render_kv_row", "render_stage_header_line", "strip_ansi"] {
            assert!(
                !statement.contains(name) || gated,
                "`{name}` is re-exported without the test-helpers gate:\n{statement}"
            );
        }
    }
}

/// The ANSI stripper is defined once, in the log renderer. Three
/// definitions existed — two of them in the CLI's integration tests — and
/// each answered a different question about what an escape sequence is, so
/// a test could pass against a line the renderer never produced.
///
/// The needle is assembled at runtime so this test's own source does not
/// read as a definition.
#[test]
fn the_ansi_stripper_is_defined_once_in_the_workspace() {
    let needle = format!("fn {}(", "strip_ansi");
    let mut defs = Vec::new();
    for source in workspace_sources() {
        let text = std::fs::read_to_string(&source).expect("readable source");
        for _ in 0..text.matches(&needle).count() {
            defs.push(crate::path_util::slash_display(&source));
        }
    }
    assert_eq!(
        defs.len(),
        1,
        "the stripper belongs to the renderer that writes the escapes: {defs:?}"
    );
    assert!(
        defs[0].contains("core/src/log/render.rs"),
        "the one definition is the renderer's: {defs:?}"
    );
}

/// The directory-read detector must see both ways a source names the extension. A
/// `.ends_with(".rs")` walker contains no `"rs"` token, so a detector
/// spelled only the first way lets it through with a passing suite.
#[test]
fn the_walk_detector_reads_both_extension_spellings() {
    assert!(is_rust_source_walk(
        "fn a(d: &Path) { for e in std::fs::read_dir(d)? { if e.path().extension() == Some(\"rs\".as_ref()) {} } }"
    ));
    assert!(is_rust_source_walk(
        "fn b(d: &Path) { for e in std::fs::read_dir(d)? { if e.path().to_string_lossy().ends_with(\".rs\") {} } }"
    ));
    // A crate listing that hands each `src/` to a shared scanner never
    // names an extension, and is the shape five tests had re-spelled.
    assert!(is_rust_source_walk(
        "fn c(d: &Path) { for e in std::fs::read_dir(d)? { out.extend(rust_sources(&e)); } }"
    ));
    // A directory read that neither asks about the extension nor collects
    // sources is not a Rust-source directory read.
    assert!(!is_rust_source_walk(
        "fn d(d: &Path) { std::fs::read_dir(d) }"
    ));
}

/// A trait method with no body ends at its `;`, so the items after the
/// trait are bodies and items of their own and not part of it.
#[test]
fn a_declaration_without_a_body_ends_at_its_semicolon() {
    // `fn` is split across literals so the source walk of this file reads
    // no function here.
    let src = concat!(
        "pub trait Entries {\n",
        "    f",
        "n write_into<W>(\n        self,\n        tar: W,\n    ) -> Result<()>;\n",
        "}\n\n",
        "pub f",
        "n writer(p: &Path) {\n    let _ = std::fs::write(p, b);\n}\n\n",
        "static S: u8 = 1;\n",
    );
    assert_eq!(
        function_bodies(src),
        vec![
            concat!(
                "    f",
                "n write_into<W>(\n        self,\n        tar: W,\n    ) -> Result<()>;"
            ),
            concat!(
                "pub f",
                "n writer(p: &Path) {\n    let _ = std::fs::write(p, b);\n}"
            ),
        ]
    );
    assert_eq!(item_initializers(src), vec!["static S: u8 = 1;"]);
}

/// Every `fn` spelling this workspace contains must open a body, or a
/// structural guard composing the split simply never examines the
/// function — the shape it was built to catch passes unseen.
#[test]
fn function_bodies_opens_every_fn_spelling() {
    let src = "\
fn plain() {
}
pub fn public() {
}
pub(crate) fn crate_scoped() {
}
pub(super) fn super_scoped() {
}
pub(in crate::a) fn path_scoped() {
}
async fn asynchronous() {
}
const fn constant() {
}
unsafe fn unsafely() {
}
pub async unsafe fn qualified() {
}
unsafe extern \"C\" fn abi() {
}
const NOT_A_FN: usize = 1;
unsafe impl Send for NotAFn {
}
";
    let names: Vec<String> = function_bodies(src)
        .iter()
        .map(|b| {
            b.split_once("fn ")
                .and_then(|(_, rest)| rest.split('(').next())
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    assert_eq!(
        names,
        vec![
            "plain",
            "public",
            "crate_scoped",
            "super_scoped",
            "path_scoped",
            "asynchronous",
            "constant",
            "unsafely",
            "qualified",
            "abi",
        ],
    );
}

/// Whether a function body lists the production sources of every crate:
/// through `workspace_production_sources`, or `workspace_crate_dirs` with
/// `rust_sources`.
fn lists_the_production_sources(body: &str) -> bool {
    body.contains("workspace_production_sources(")
        || (body.contains("workspace_crate_dirs(") && body.contains("rust_sources("))
}

/// Whether a function body cuts a source to its production half.
fn cuts_a_source(body: &str) -> bool {
    body.contains("production_half(")
}

/// Whether a function body lists the workspace's production sources and
/// cuts each one to its production half itself. [`production_corpus`]
/// does both once per test binary; a scan that repeats them reads and
/// splits every file of the workspace again, which cost two scans a
/// minute between them.
fn splits_the_production_sources_itself(body: &str) -> bool {
    lists_the_production_sources(body) && cuts_a_source(body)
}

/// The name a function body declares.
fn body_name(body: &str) -> String {
    body.split_once("fn ")
        .and_then(|(_, rest)| rest.split(['(', '<']).next())
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// Whether `body` calls the function `name`: `name(` with no identifier
/// character before it, outside the body's own signature.
fn calls(body: &str, name: &str) -> bool {
    let needle = format!("{name}(");
    let signature = format!("fn {name}");
    body.match_indices(&needle).any(|(at, _)| {
        let before = body[..at].chars().next_back();
        !before.is_some_and(|c| c.is_alphanumeric() || c == '_')
            && !body[..at + name.len()].ends_with(&signature)
    })
}

/// The functions of one source that list the workspace's production
/// sources and cut each one, on their own or through a function of the
/// same source they call: a scan that lists the paths and hands each to
/// a helper that cuts it is reported, and so is the helper pair the
/// other way round. Calls are followed one level, and a call of
/// [`production_corpus`] is not followed, since iterating the corpus is
/// the shape this asks for.
fn private_splits_in(text: &str) -> Vec<String> {
    let bodies = function_bodies(text);
    let names: Vec<String> = bodies.iter().map(|b| body_name(b)).collect();
    let mut out = Vec::new();
    for (body, name) in bodies.iter().zip(&names) {
        let callees: Vec<&String> = bodies
            .iter()
            .zip(&names)
            .filter(|(_, callee)| {
                *callee != name && callee.as_str() != "production_corpus" && calls(body, callee)
            })
            .map(|(callee_body, _)| callee_body)
            .collect();
        let lists = lists_the_production_sources(body)
            || callees.iter().any(|c| lists_the_production_sources(c));
        let cuts = cuts_a_source(body) || callees.iter().any(|c| cuts_a_source(c));
        if lists && cuts {
            out.push(name.clone());
        }
    }
    out
}

/// A body that lists the production sources and cuts each one itself is
/// reported, and one that iterates the corpus is not.
#[test]
fn the_corpus_detector_reports_a_scan_that_splits_the_sources_itself() {
    assert!(splits_the_production_sources_itself(
        "fn a() { for p in workspace_production_sources() { let t = read(&p); scan(production_half(&t)); } }"
    ));
    assert!(!splits_the_production_sources_itself(
        "fn b() { for source in production_corpus() { scan(&source.text); } }"
    ));
    // Listing the paths alone, without cutting each file, is a different
    // question the corpus does not answer.
    assert!(!splits_the_production_sources_itself(
        "fn c() { let n = workspace_production_sources().len(); }"
    ));
}

/// A split spread over a scan and a helper of the same source is
/// reported whichever half the helper does, and so is a listing through
/// `workspace_crate_dirs` and `rust_sources`. Iterating the corpus, or a
/// helper two calls away, is not followed.
#[test]
fn the_corpus_detector_follows_a_split_into_a_helper() {
    // Each fixture line is one function written with `\n` escapes, so
    // the scan of this file does not read the fixtures as functions.
    let lists_then_helper_cuts = [
        "fn scan() {\n    for p in workspace_production_sources() {\n        check(&p);\n    }\n}",
        "fn check(p: &Path) {\n    look(production_half(&read(p)));\n}",
    ]
    .join("\n");
    assert_eq!(
        private_splits_in(&lists_then_helper_cuts),
        vec!["scan".to_string()]
    );
    let helper_lists = [
        "fn paths() -> Vec<PathBuf> {\n    workspace_production_sources()\n}",
        "fn scan() {\n    for p in paths() {\n        look(production_half(&read(&p)));\n    }\n}",
    ]
    .join("\n");
    assert_eq!(private_splits_in(&helper_lists), vec!["scan".to_string()]);
    let crate_dirs = "fn scan() {\n    for k in workspace_crate_dirs() {\n        for p in rust_sources(&k) {\n            look(production_half(&read(&p)));\n        }\n    }\n}";
    assert_eq!(private_splits_in(crate_dirs), vec!["scan".to_string()]);
    let corpus = [
        "fn production_corpus() {\n    for p in workspace_production_sources() {\n        production_half(&read(&p));\n    }\n}",
        "fn scan() {\n    for s in production_corpus() {\n        look(&s.text);\n    }\n}",
    ]
    .join("\n");
    assert_eq!(
        private_splits_in(&corpus),
        vec!["production_corpus".to_string()],
        "iterating the corpus is not a split"
    );
    let two_levels = [
        "fn scan() {\n    for p in workspace_production_sources() {\n        outer(&p);\n    }\n}",
        "fn outer(p: &Path) {\n    inner(p);\n}",
        "fn inner(p: &Path) {\n    look(production_half(&read(p)));\n}",
    ]
    .join("\n");
    assert!(private_splits_in(&two_levels).is_empty());
    let crate_local = "fn scan() {\n    for p in rust_sources(&crate_src()) {\n        look(production_half(&read(&p)));\n    }\n}";
    assert!(
        private_splits_in(crate_local).is_empty(),
        "one crate's sources are not the workspace corpus"
    );
}

#[test]
fn every_rust_source_walk_comes_from_the_shared_scanner() {
    let mut walks = Vec::new();
    let mut private_splits = Vec::new();
    for source in workspace_sources() {
        let text = std::fs::read_to_string(&source).expect("readable source");
        let shown = crate::path_util::slash_display(&source);
        for name in private_splits_in(&text) {
            private_splits.push(format!("{shown}: {name}"));
        }
        for body in function_bodies(&text) {
            if is_rust_source_walk(&body) {
                walks.push(format!("{shown}: {}", body_name(&body)));
            }
        }
    }
    // `production_corpus` builds the corpus, and the detector and its
    // fixture tests carry the needles the detector looks for.
    const CORPUS_ALLOWED: [&str; 5] = [
        "core/src/test_helpers/test_sources.rs: production_corpus",
        "core/src/test_helpers/test_sources/tests.rs: splits_the_production_sources_itself",
        "core/src/test_helpers/test_sources/tests.rs: private_splits_in",
        "core/src/test_helpers/test_sources/tests.rs: the_corpus_detector_reports_a_scan_that_splits_the_sources_itself",
        "core/src/test_helpers/test_sources/tests.rs: the_corpus_detector_follows_a_split_into_a_helper",
    ];
    let mut found: Vec<String> = private_splits
        .iter()
        .map(|w| {
            CORPUS_ALLOWED
                .iter()
                .find(|a| w.ends_with(*a))
                .map_or_else(|| w.clone(), |a| (*a).to_string())
        })
        .collect();
    found.sort();
    let mut expected: Vec<String> = CORPUS_ALLOWED.iter().map(|a| (*a).to_string()).collect();
    expected.sort();
    assert_eq!(
        found, expected,
        "a scan that lists `workspace_production_sources` and cuts each file \
         with `production_half`, itself or through a helper it calls: iterate \
         `production_corpus` and read `source.path`, `source.text` and \
         `source.bodies`"
    );
    // `crate_has_binary_target` lists one crate's `src/bin` to answer
    // whether a binary target exists at all; it collects no source to
    // scan, so it is not a directory read this module can serve.
    // `is_rust_source_walk` is the detector and its own test fixture
    // carries the needles it looks for, so both match themselves.
    const ALLOWED: [&str; 4] = [
        "core/src/test_helpers/test_sources/tests.rs: is_rust_source_walk",
        "core/src/test_helpers/test_sources.rs: partition_sources",
        "core/src/test_helpers/test_sources/tests.rs: the_walk_detector_reads_both_extension_spellings",
        "stage-build/src/command.rs: crate_has_binary_target",
    ];
    let mut found: Vec<String> = walks
        .iter()
        .map(|w| {
            ALLOWED
                .iter()
                .find(|a| w.ends_with(*a))
                .map_or_else(|| w.clone(), |a| (*a).to_string())
        })
        .collect();
    found.sort();
    let mut expected: Vec<String> = ALLOWED.iter().map(|a| (*a).to_string()).collect();
    expected.sort();
    assert_eq!(
        found, expected,
        "a Rust-source directory read outside the shared scanner: it must take its \
         files from `rust_sources` / `test_sources`"
    );
}

/// The directory read skips a `tests/` module directory only while its
/// parent declares it under a test-only `cfg`: gated, the read yields
/// only the parent module; ungated, the read fails, so the production
/// code it would have scanned is never dropped unnoticed.
#[test]
fn walk_skips_only_a_gated_tests_directory() {
    let tmp = tempfile::TempDir::new().unwrap();
    let module = tmp.path().join("m");
    std::fs::create_dir_all(module.join("tests")).unwrap();
    std::fs::write(module.join("tests").join("mod.rs"), "").unwrap();
    std::fs::write(module.join("mod.rs"), "#[cfg(test)]\nmod tests;\n").unwrap();
    assert_eq!(rust_sources(&module), vec![module.join("mod.rs")]);

    std::fs::write(module.join("mod.rs"), "mod tests;\n").unwrap();
    assert!(
        std::panic::catch_unwind(|| rust_sources(&module)).is_err(),
        "an ungated tests/ directory must fail the directory read"
    );
}

/// Lay out `<tmp>/<parent>` with the given parent-module text and a
/// `tests.rs` (or `tests/` directory) inside `<tmp>/m`; returns the
/// module path the premise check is asked about.
fn synthetic_module(tmp: &Path, parent_file: &str, parent_text: &str, tests_dir: bool) -> PathBuf {
    let module = tmp.join("m");
    std::fs::create_dir_all(&module).unwrap();
    std::fs::write(tmp.join(parent_file), parent_text).unwrap();
    if tests_dir {
        let dir = module.join("tests");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("mod.rs"), "").unwrap();
        dir
    } else {
        let file = module.join("tests.rs");
        std::fs::write(&file, "").unwrap();
        file
    }
}

/// `#[cfg(test)] mod tests;` on one line is a gated declaration.
#[test]
fn cfg_test_on_the_same_line_is_accepted() {
    let tmp = tempfile::TempDir::new().unwrap();
    let tests = synthetic_module(tmp.path(), "m/mod.rs", "#[cfg(test)] mod tests;\n", false);
    declared_under_test_cfg(&tests).unwrap();
}

/// A second attribute between `#[cfg(test)]` and the item is still gated.
#[test]
fn cfg_test_above_another_attribute_is_accepted() {
    let tmp = tempfile::TempDir::new().unwrap();
    let tests = synthetic_module(
        tmp.path(),
        "m/mod.rs",
        "#[cfg(test)]\n#[allow(clippy::unwrap_used)]\nmod tests;\n",
        false,
    );
    declared_under_test_cfg(&tests).unwrap();
}

/// A doc comment between `#[cfg(test)]` and the item is still gated.
#[test]
fn cfg_test_above_a_doc_comment_is_accepted() {
    let tmp = tempfile::TempDir::new().unwrap();
    let tests = synthetic_module(
        tmp.path(),
        "m/mod.rs",
        "#[cfg(test)]\n/// Unit tests.\npub(crate) mod tests;\n",
        false,
    );
    declared_under_test_cfg(&tests).unwrap();
}

/// An `all(…)` conjunction naming `test` gates the module.
#[test]
fn cfg_all_test_and_unix_is_accepted() {
    let tmp = tempfile::TempDir::new().unwrap();
    let tests = synthetic_module(
        tmp.path(),
        "m/mod.rs",
        "#[cfg(all(test, unix))]\nmod tests;\n",
        false,
    );
    declared_under_test_cfg(&tests).unwrap();
}

/// An `any(…)` disjunction compiles the module into a production build
/// whenever another term holds, so it never gates — and the failure
/// names both files, like every other ungated declaration.
#[test]
fn cfg_any_test_or_feature_is_rejected() {
    let tmp = tempfile::TempDir::new().unwrap();
    let tests = synthetic_module(
        tmp.path(),
        "m/mod.rs",
        "#[cfg(any(test, feature = \"x\"))]\nmod tests;\n",
        false,
    );
    let msg = declared_under_test_cfg(&tests).expect_err("`any(…)` is not a test-only gate");
    let parent = tmp.path().join("m").join("mod.rs");
    assert!(
        msg.contains(&tests.display().to_string()) && msg.contains(&parent.display().to_string()),
        "message must name the module file and its parent: {msg}"
    );
}

/// A `not(…)` term BESIDE a top-level `test` is a legitimate gate: the
/// conjunction still cannot hold outside `cargo test`.
#[test]
fn cfg_all_test_and_not_windows_is_accepted() {
    let tmp = tempfile::TempDir::new().unwrap();
    let tests = synthetic_module(
        tmp.path(),
        "m/mod.rs",
        "#[cfg(all(test, not(windows)))]\nmod tests;\n",
        false,
    );
    declared_under_test_cfg(&tests).unwrap();
}

/// The `test` term of an `all(…)` may sit anywhere in the list.
#[test]
fn cfg_all_feature_then_test_is_accepted() {
    let tmp = tempfile::TempDir::new().unwrap();
    let tests = synthetic_module(
        tmp.path(),
        "m/mod.rs",
        "#[cfg(all(feature = \"x\", test))]\nmod tests;\n",
        false,
    );
    declared_under_test_cfg(&tests).unwrap();
}

/// `not(test)` compiles the module OUTSIDE tests, so it never gates.
#[test]
fn cfg_not_test_is_rejected() {
    let tmp = tempfile::TempDir::new().unwrap();
    let tests = synthetic_module(
        tmp.path(),
        "m/mod.rs",
        "#[cfg(not(test))]\nmod tests;\n",
        false,
    );
    let msg = declared_under_test_cfg(&tests).expect_err("`not(test)` is not a test-only gate");
    let parent = tmp.path().join("m").join("mod.rs");
    assert!(
        msg.contains(&tests.display().to_string()) && msg.contains(&parent.display().to_string()),
        "message must name the module file and its parent: {msg}"
    );
}

/// The predicate shapes the parser rules on, straight to the predicate.
#[test]
fn only_a_test_only_predicate_gates() {
    for line in [
        "#[cfg(test)]",
        "  #[cfg(test)] mod tests;",
        "#[cfg(all(test, unix))]",
        "#[cfg(all(test, not(windows)))]",
        "#[cfg(all(feature = \"x\", test))]",
        "#[cfg(all(all(test), unix))]",
    ] {
        assert!(is_test_only_cfg(line), "{line}");
    }
    for line in [
        "#[cfg(any(test, feature = \"x\"))]",
        "#[cfg(all(any(test, unix), windows))]",
        "#[cfg(not(test))]",
        "#[cfg(not(all(test, unix)))]",
        "#[cfg(feature = \"testing\")]",
        "#[cfg(unix)]",
        "// gated by #[cfg(test)] somewhere else",
        "mod tests;",
    ] {
        assert!(!is_test_only_cfg(line), "{line}");
    }
}

/// The 2018 layout declares `m/tests.rs` from `m.rs` beside the directory.
#[test]
fn sibling_parent_file_is_found() {
    let tmp = tempfile::TempDir::new().unwrap();
    let tests = synthetic_module(tmp.path(), "m.rs", "#[cfg(test)]\nmod tests;\n", false);
    declared_under_test_cfg(&tests).unwrap();
}

/// A `tests/` directory needs the same gated declaration.
#[test]
fn tests_directory_needs_the_same_declaration() {
    let tmp = tempfile::TempDir::new().unwrap();
    let tests = synthetic_module(tmp.path(), "m/mod.rs", "#[cfg(test)]\nmod tests;\n", true);
    declared_under_test_cfg(&tests).unwrap();

    std::fs::write(tests.parent().unwrap().join("mod.rs"), "mod tests;\n").unwrap();
    declared_under_test_cfg(&tests).expect_err("an ungated tests/ directory is not declared");
}

/// A comment ending in `mod tests` is not the item; the real gated item
/// below it is what the check must find.
#[test]
fn comment_ending_in_mod_tests_is_not_the_item() {
    let tmp = tempfile::TempDir::new().unwrap();
    let tests = synthetic_module(
        tmp.path(),
        "m/mod.rs",
        "// helpers shared with mod tests\nfn helper() {}\n#[cfg(test)]\nmod tests;\n",
        false,
    );
    declared_under_test_cfg(&tests).unwrap();
}

/// An ungated `mod tests;` fails with a message naming both files.
#[test]
fn ungated_mod_tests_fails_naming_both_files() {
    let tmp = tempfile::TempDir::new().unwrap();
    let tests = synthetic_module(tmp.path(), "m/mod.rs", "mod tests;\n", false);
    let msg = declared_under_test_cfg(&tests).expect_err("an ungated declaration is rejected");
    let parent = tmp.path().join("m").join("mod.rs");
    assert!(
        msg.contains(&tests.display().to_string()) && msg.contains(&parent.display().to_string()),
        "message must name the module file and its parent: {msg}"
    );
}

/// A parent that declares no `mod <stem>;` at all names both files too.
#[test]
fn missing_declaration_fails_naming_both_files() {
    let tmp = tempfile::TempDir::new().unwrap();
    let tests = synthetic_module(tmp.path(), "m/mod.rs", "fn helper() {}\n", false);
    let msg = declared_under_test_cfg(&tests).expect_err("no declaration is rejected");
    let parent = tmp.path().join("m").join("mod.rs");
    assert!(
        msg.contains("mod tests;")
            && msg.contains(&tests.display().to_string())
            && msg.contains(&parent.display().to_string()),
        "message must name the missing item, the module file and its parent: {msg}"
    );
}

/// The inline test module starts at a top-level test-only `cfg` gating a
/// body opened in place — the `all(test, …)` spelling included — and the
/// production text before it is returned byte-exact.
#[test]
fn production_half_stops_at_the_inline_test_module() {
    let src = "fn a() {}\n\n#[cfg(all(test, unix))]\n/// docs\n#[allow(dead_code)]\nmod tests {\n    fn b() {}\n}\n";
    assert_eq!(production_half(src), "fn a() {}\n\n");
}

/// A `mod tests;` declaration names a sibling file the name rules
/// classify; the production items after it stay in the production half.
#[test]
fn production_half_keeps_the_items_after_a_sibling_declaration() {
    let src = "#[cfg(test)]\nmod tests;\n\nfn later() {}\n";
    assert_eq!(production_half(src), src);
}

/// The inline test module is found in each of the shapes it is written
/// in: attribute and header on one line, a comment after the `{`, a
/// block comment between attribute and header, a `cfg_attr(test, …)`
/// attribute in the run, which is cut with the module, and an attribute
/// spread over several lines. A declaration that shares the line with a
/// production module is not one.
#[test]
fn production_half_finds_every_shape_of_the_inline_test_module() {
    let prod = "fn a() {}\n\n";
    for module in [
        "#[cfg(test)] mod tests {\n    fn b() {}\n}\n",
        "#[cfg(test)]\nmod tests { // unit tests\n    fn b() {}\n}\n",
        "#[cfg(test)]\nmod tests { /* unit tests */\n}\n",
        "#[cfg(test)]\n/* the tests\n   for a */\nmod tests {\n}\n",
        "#[cfg(test)]\n/* the tests for a */\nmod tests {\n}\n",
        "#[cfg_attr(test, allow(dead_code))]\n#[cfg(test)]\nmod tests {\n}\n",
        "#[cfg(test)]\n#[cfg_attr(test, allow(dead_code))]\nmod tests {\n}\n",
        "#[allow(dead_code)] #[cfg(all(test, unix))] pub(crate) mod tests {\n}\n",
        "#[cfg(test)]\n\nmod tests {\n}\n",
        "#[cfg(all(\n    test,\n    unix\n))]\nmod tests {\n}\n",
        "#[cfg(all(\n    test,\n    unix\n))] mod tests {\n}\n",
        "#[allow(dead_code)] // ranges like [a, b)\n#[cfg(test)]\nmod tests {\n}\n",
        "#[cfg_attr(test, doc = \"[\")]\n#[cfg(test)]\nmod tests {\n}\n",
        "#[cfg(all(\n    feature = \"a]\",\n    test\n))]\nmod tests {\n}\n",
        "#[cfg(test)]\nmod r#tests {\n}\n",
        "#[cfg(all( // why\n    test, unix))]\nmod tests {\n}\n",
        "#[cfg(all( /* why, [ */ test, unix))]\nmod tests {\n}\n",
        "#[my_attr('\"')]\n#[cfg(test)]\nmod tests {\n}\n",
        "#[my_attr('[')]\n#[cfg(test)]\nmod tests {\n}\n",
        "#[my_attr(']', '\\'')]\n#[cfg(test)]\nmod tests {\n}\n",
        "#[doc = r#\"a \" ] b\"#]\n#[cfg(test)]\nmod tests {\n}\n",
        "#[doc = r\"[\"]\n#[cfg(test)]\nmod tests {\n}\n",
        "#[my_attr(br\"\\\")]\n#[cfg(test)]\nmod tests {\n}\n",
        "#[my_attr(br#\"q \" ] \"#)]\n#[cfg(test)]\nmod tests {\n}\n",
        "#[my_attr(cr\"\\\")]\n#[cfg(test)]\nmod tests {\n}\n",
        "#[my_attr(cr#\"q \" ] \"#)]\n#[cfg(test)]\nmod tests {\n}\n",
    ] {
        let src = format!("{prod}{module}");
        assert_eq!(production_half(&src), prod, "{module}");
    }
    for not_a_module in [
        "#[cfg(test)] mod a; mod prod {\n}\n",
        "#[cfg_attr(test, allow(dead_code))]\nmod prod {\n}\n",
        "#[cfg(test)] mod tests;\nfn later() {}\n",
        "#[cfg(test)] fn helper() {}\nmod later {\n}\n",
        "// #[cfg(test)]\nmod prod {\n}\n",
        "#[cfg_attr(test, doc = \"[\")]\nfn prod() {}\n#[cfg(test)]\nmod r#a b {\n}\n",
        "#[cfg(all(unix /* , test */))]\nmod prod {\n}\n",
        "#[cfg(all(unix, // test\n))]\nmod prod {\n}\n",
        "#[my_attr('\"')]\nfn prod() {}\n",
    ] {
        let src = format!("{prod}{not_a_module}");
        assert_eq!(production_half(&src), src, "{not_a_module}");
    }
}

/// Neither a non-test `cfg` nor a test `cfg` nested inside another item
/// starts the inline test module.
#[test]
fn production_half_ignores_non_test_and_nested_cfgs() {
    let src = "#[cfg(unix)]\nmod posix {\n    #[cfg(test)]\n    mod inner {}\n}\n#[cfg(not(test))]\nfn prod() {}\n";
    assert_eq!(production_half(src), src);
}

/// The three name rules, and the shapes that look like them but are not.
#[test]
fn name_rules_match_the_awk_lexer() {
    for path in [
        "crates/demo/src/tests.rs",
        "crates/demo/src/foo_tests.rs",
        "crates/demo/src/_tests.rs",
        "crates/demo/tests/integration.rs",
        "crates/demo/tests/nested/case.rs",
    ] {
        assert!(is_test_source_path(Path::new(path)), "{path}");
    }
    for path in [
        "crates/demo/src/lib.rs",
        "crates/demo/src/mytests.rs",
        "crates/demo/src/Foo_tests.rs",
        "crates/demo/src/tests.rs.bak",
        "crates/demo/src/process/tests/mod.rs",
        "crates/demo/tests",
        "src/tests/helper.rs",
    ] {
        assert!(!is_test_source_path(Path::new(path)), "{path}");
    }
}

/// `production_half` stops at the first inline test module, so a
/// production item written after one is invisible to every structural
/// test that reads the production half. Each production source keeps
/// its inline test modules at the end, after the last production item.
#[test]
fn no_production_item_follows_an_inline_test_module() {
    const ITEM_STARTS: &[&str] = &[
        "pub ",
        "pub(",
        "fn ",
        "async fn ",
        "const ",
        "static ",
        "struct ",
        "enum ",
        "impl ",
        "impl<",
        "trait ",
        "type ",
        "unsafe ",
        "macro_rules!",
        "use ",
        "mod ",
    ];
    let mut stranded = Vec::new();
    for source in production_corpus() {
        let path = source.path.to_string_lossy().replace('\\', "/");
        // The helpers are test code compiled under a feature, and their
        // own fixtures hold column-0 items inside string literals.
        if path.contains("/test_helpers/") {
            continue;
        }
        // The corpus holds only the production half, and this scan reads
        // what follows it. The file is cut again from this one read so a
        // file edited since the corpus was read is still cut where its
        // own test module starts.
        let text = std::fs::read_to_string(&source.path).expect("read source");
        let tail = &text[production_half(&text).len()..];
        let lines: Vec<&str> = tail.lines().collect();
        let mut in_block_comment = false;
        for (index, line) in lines.iter().enumerate() {
            if in_block_comment {
                in_block_comment = !line.contains("*/");
                continue;
            }
            if let Some(body) = line.strip_prefix("/*") {
                in_block_comment = !body.contains("*/");
                continue;
            }
            let (same_line_gate, item) = if line.starts_with("#[") {
                leading_attributes(line)
            } else {
                (false, *line)
            };
            if !ITEM_STARTS.iter().any(|start| item.starts_with(start)) {
                continue;
            }
            let gated = same_line_gate
                || lines[..index]
                    .iter()
                    .rev()
                    .take_while(|above| {
                        ["#[", "//", "/*", " *", "*/"]
                            .iter()
                            .any(|start| above.starts_with(start))
                    })
                    .any(|above| above.starts_with("#[") && leading_attributes(above).0);
            if !gated {
                stranded.push(format!("{path}: {line}"));
            }
        }
    }
    assert!(
        stranded.is_empty(),
        "move the inline test module above these items to the end of its file: {stranded:#?}"
    );
}
