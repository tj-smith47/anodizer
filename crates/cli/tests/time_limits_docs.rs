//! The fixed time limits the release-resilience page lists are the limits
//! the code runs under.
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

use anodizer_core::test_helpers::docs_pages::read_docs_page;
use anodizer_core::test_helpers::test_sources::{cached_regex, production_corpus};
use anodizer_core::text::duration_text;
use std::collections::BTreeMap;
use std::time::Duration;

/// The `*_TIMEOUT` consts that bound no process, so the page's table, whose
/// limits end the process tree of a call, does not list them. Keyed by the
/// file (from `crates/`) and the name, since three files name a
/// `PROBE_TIMEOUT`.
const NOT_ON_THE_PAGE: &[(&str, &str, &str)] = &[
    (
        "crates/stage-release/src/preflight.rs",
        "PROBE_TIMEOUT",
        "the request limit of an HTTP client; it ends no process",
    ),
    (
        "crates/stage-publish/src/publisher_preflight.rs",
        "PROBE_TIMEOUT",
        "the request limit of an HTTP client; it ends no process",
    ),
    (
        "crates/stage-verify-release/src/registry.rs",
        "PROBE_TIMEOUT",
        "the request limit of an HTTP client; it ends no process",
    ),
    (
        "crates/stage-publish/src/chocolatey/publisher.rs",
        "CHOCO_PROBE_TIMEOUT",
        "the request limit of an HTTP client; it ends no process",
    ),
    (
        "crates/stage-publish/src/post_publish/chocolatey.rs",
        "REQUEST_TIMEOUT",
        "the request limit of an HTTP client; it ends no process",
    ),
    (
        "crates/stage-publish/src/post_publish/winget.rs",
        "REQUEST_TIMEOUT",
        "the request limit of an HTTP client; it ends no process",
    ),
    (
        "crates/core/src/git/github_probe.rs",
        "REPO_PROBE_TIMEOUT",
        "the request limit of an HTTP client; it ends no process",
    ),
    (
        "crates/core/src/content_source.rs",
        "HTTP_TIMEOUT",
        "the request limit of an HTTP client; it ends no process",
    ),
    (
        "crates/core/src/content_source.rs",
        "HTTP_CONNECT_TIMEOUT",
        "the connect limit of an HTTP client; it ends no process",
    ),
    (
        "crates/stage-blob/src/upload.rs",
        "ABORT_TIMEOUT",
        "the limit on an object store's abort request; it ends no process",
    ),
    (
        "crates/stage-blob/src/preflight.rs",
        "PREFLIGHT_PROBE_TIMEOUT",
        "the limit on an object store probe; it ends no process",
    ),
    (
        "crates/stage-verify-release/src/snap_store.rs",
        "PROBE_TIMEOUT",
        "the request limit of an HTTP client; it ends no process",
    ),
];

/// One free `*_TIMEOUT` const of the production code.
struct Limit {
    file: String,
    name: String,
    value: Duration,
    doc: String,
}

/// Every free `const <NAME>_TIMEOUT: Duration` of the production corpus (an
/// associated const of a config type is a default with a config key, and is
/// left out), with its value and its doc comment.
fn code_limits() -> Vec<Limit> {
    let decl = cached_regex(
        r"^(?:pub(?:\([a-z]+\))? )?const ([A-Z0-9_]+_TIMEOUT): (?:std::time::)?Duration\s*=\s*(?:std::time::)?Duration::from_secs\(\s*([0-9]+)(?:\s*\*\s*([0-9]+))?\s*\)",
    );
    let any_decl = cached_regex(r"^(?:pub(?:\([a-z]+\))? )?const ([A-Z0-9_]+_TIMEOUT): ");
    let mut limits = Vec::new();
    for source in production_corpus() {
        let path = source.path.to_string_lossy().replace('\\', "/");
        let file = match path.find("crates/") {
            Some(at) => path[at..].to_string(),
            None => continue,
        };
        if file.contains("/test_helpers/") || file.starts_with("crates/xtask/") {
            continue;
        }
        let lines: Vec<&str> = source.text.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            let Some(any) = any_decl.captures(line) else {
                continue;
            };
            let joined = format!("{line} {}", lines.get(i + 1).copied().unwrap_or(""));
            let caps = decl.captures(&joined).unwrap_or_else(|| {
                panic!(
                    "{file}: `{}` is not written `Duration::from_secs(N)` or `from_secs(N * M)`, so its value cannot be read",
                    &any[1]
                )
            });
            let secs: u64 = caps[2].parse().expect("digits");
            let factor: u64 = caps
                .get(3)
                .map_or(1, |m| m.as_str().parse().expect("digits"));
            let mut doc: Vec<&str> = lines[..i]
                .iter()
                .rev()
                .take_while(|l| l.trim_start().starts_with("///"))
                .map(|l| l.trim_start().trim_start_matches("///").trim())
                .collect();
            doc.reverse();
            limits.push(Limit {
                file: file.clone(),
                name: caps[1].to_string(),
                value: Duration::from_secs(secs * factor),
                doc: doc.join(" "),
            });
        }
    }
    limits
}

/// The page's table, by const name: (value, bounds).
fn page_rows(section: &str) -> BTreeMap<String, (String, String)> {
    section
        .lines()
        .filter_map(|line| {
            let cells: Vec<&str> = line.split('|').map(str::trim).collect();
            let name = cells.get(1)?.strip_prefix('`')?.strip_suffix('`')?;
            Some((
                name.to_string(),
                (cells.get(2)?.to_string(), cells.get(3)?.to_string()),
            ))
        })
        .collect()
}

/// The text of every code span in a cell.
fn code_spans(cell: &str) -> Vec<&str> {
    cell.split('`').skip(1).step_by(2).collect()
}

#[test]
fn the_fixed_time_limits_on_the_resilience_page_are_the_limits_the_code_runs_under() {
    let page = read_docs_page("advanced/release-resilience.md");
    let section = page
        .split("\n## Fixed time limits\n")
        .nth(1)
        .and_then(|rest| rest.split("\n## ").next())
        .expect("release-resilience.md has a `## Fixed time limits` section");
    let rows = page_rows(section);
    let limits = code_limits();
    assert!(
        limits.len() >= 30,
        "the scan found {} `*_TIMEOUT` consts; it has stopped reading them",
        limits.len()
    );

    let mut problems = Vec::new();
    let mut on_page: BTreeMap<&str, &Limit> = BTreeMap::new();
    for limit in &limits {
        let excused = NOT_ON_THE_PAGE
            .iter()
            .any(|(file, name, _)| *file == limit.file && *name == limit.name);
        if excused {
            if rows.contains_key(&limit.name) {
                problems.push(format!(
                    "{} ({}) is on the page and in NOT_ON_THE_PAGE",
                    limit.name, limit.file
                ));
            }
            continue;
        }
        if let Some(other) = on_page.insert(&limit.name, limit) {
            problems.push(format!(
                "{} is declared in {} and {}; the page names it once",
                limit.name, other.file, limit.file
            ));
        }
        let Some((value, bounds)) = rows.get(&limit.name) else {
            problems.push(format!(
                "{} ({}, {}) is not on the page; add a row, or list it in NOT_ON_THE_PAGE with the reason",
                limit.name,
                limit.file,
                duration_text(limit.value)
            ));
            continue;
        };
        if *value != duration_text(limit.value) {
            problems.push(format!(
                "{}: the page says {value}, the code {}",
                limit.name,
                duration_text(limit.value)
            ));
        }
        let spans = code_spans(bounds);
        if spans.is_empty() {
            problems.push(format!(
                "{}: the Bounds cell names no command in a code span",
                limit.name
            ));
        }
        for span in spans {
            if !limit.doc.contains(span) {
                problems.push(format!(
                    "{}: the Bounds cell names `{span}`, which the const's doc comment in {} does not",
                    limit.name, limit.file
                ));
            }
        }
    }
    for name in rows.keys() {
        if !on_page.contains_key(name.as_str()) {
            problems.push(format!(
                "the page lists {name}, which no production code declares"
            ));
        }
    }
    for (file, name, _) in NOT_ON_THE_PAGE {
        if !limits.iter().any(|l| l.file == *file && l.name == *name) {
            problems.push(format!(
                "NOT_ON_THE_PAGE names {name} in {file}, which is gone"
            ));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));

    let key_default =
        duration_text(anodizer_core::config::PreflightConfig::DEFAULT_CARGO_DRY_RUN_TIMEOUT);
    assert!(
        section.contains(&format!(
            "`preflight.cargo_dry_run_timeout` (default {key_default})"
        )),
        "the section names the dry-run key with its default {key_default}"
    );
}

#[test]
fn the_limit_scan_reads_a_value_and_the_code_spans_of_a_cell() {
    assert_eq!(
        code_spans("each `gh api` call under `--paginate`"),
        ["gh api", "--paginate"]
    );
    assert!(code_spans("no span").is_empty());
    let limits = code_limits();
    let prefetch = limits
        .iter()
        .find(|l| l.name == "PREFETCH_ATTEMPT_TIMEOUT")
        .expect("the determinism prefetch limit is read");
    assert_eq!(prefetch.value, Duration::from_secs(30 * 60));
    assert!(prefetch.doc.contains("`cargo fetch`"), "{}", prefetch.doc);
}
