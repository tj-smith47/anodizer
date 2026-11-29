//! The runs the release workflow and troubleshooting pages quote for a HEAD
//! that carries no release tag are what the binary prints for that checkout.
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

mod common;
use common::*;

use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

use anodizer_core::test_helpers::docs_pages::{fenced_blocks, read_docs_page};

/// `git <args>` in `dir` with a fixed author, committer and date, so each
/// commit's id, which the quoted lines name, is the same on every host.
fn git(dir: &Path, args: &[&str]) {
    let out = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z");
            cmd
        },
        "git",
    );
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A crate `demo` whose one tag, `v0.1.0`, sits on the commit before HEAD,
/// in a checkout with an `origin` remote.
fn tag_behind_head_repo() -> TempDir {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    std::fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(
        dir.join(".anodizer.yaml"),
        "crates:\n  - name: demo\n    path: .\n    tag_template: \"v{{ .Version }}\"\n",
    )
    .unwrap();
    // The quoted lines name a seven-digit sha1 id: a sha256 repository (the
    // default from git 3.0) or a user's `core.abbrev` would print another.
    git(dir, &["init", "-q", "-b", "master", "--object-format=sha1"]);
    git(dir, &["config", "core.abbrev", "7"]);
    git(
        dir,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/demo.git",
        ],
    );
    // The quoted runs read a remote that holds the tag; the checkout stands
    // in for it, so listing its tags reaches no host.
    git(
        dir,
        &[
            "config",
            &format!("url.{}.insteadOf", dir.display()),
            "https://github.com/acme/demo.git",
        ],
    );
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "initial"]);
    git(dir, &["tag", "v0.1.0"]);
    std::fs::write(dir.join("NOTES"), "after the tag\n").unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "docs: after the tag"]);
    tmp
}

/// The `text` blocks of `section` (a heading line) on `page`, each as its
/// command line and the lines it prints.
fn quoted_runs(page: &str, section: &str) -> Vec<(String, Vec<String>)> {
    let text = read_docs_page(page);
    let depth = |line: &str| line.len() - line.trim_start_matches('#').len();
    let level = depth(section);
    let lines: Vec<&str> = text
        .lines()
        .skip_while(|line| *line != section)
        .skip(1)
        .take_while(|line| !(line.starts_with('#') && depth(line) <= level))
        .collect();
    fenced_blocks(&lines.join("\n"))
        .into_iter()
        .filter(|block| block.info == "text")
        .map(|block| {
            let mut body = block.body.lines().map(str::to_string);
            let command = body.next().unwrap();
            (command, body.collect())
        })
        .collect()
}

/// Run a quoted `$ anodizer …` command line in `dir`: whether it succeeded
/// and its non-blank output lines, each `\` read as `/`. The page quotes a
/// Unix host, where `dist.join("CHANGELOG.md")` prints `./dist/CHANGELOG.md`;
/// a Windows host prints the same path as `./dist\CHANGELOG.md`.
fn run(dir: &Path, command: &str) -> (bool, Vec<String>) {
    let args: Vec<&str> = command
        .strip_prefix("$ anodizer ")
        .unwrap_or_else(|| panic!("not an anodizer command: {command}"))
        .split_whitespace()
        .collect();
    let out = anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
        .git_remotes_refused()
        .args(&args)
        .current_dir(dir)
        .env("NO_COLOR", "1")
        .env_remove("GITHUB_TOKEN")
        .env_remove("GITHUB_ACTIONS")
        .env_remove("CI")
        .output()
        .unwrap();
    let printed = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let lines = printed
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.trim_end().replace('\\', "/"))
        .collect();
    (out.status.success(), lines)
}

/// Every quoted line of `label` (`Error`, `Warning`) on `page`.
fn quoted_label_count(page: &str, label: &str) -> usize {
    read_docs_page(page)
        .lines()
        .filter(|line| line.trim_start().starts_with(&format!("{label} ")))
        .count()
}

#[test]
fn the_runs_quoted_in_the_release_workflow_docs_are_what_a_release_prints() {
    assert!(tool_on_path("git"), "this test runs git");
    let page = "general/release-workflow.md";
    let runs = quoted_runs(page, "## The tag at HEAD");
    assert_eq!(runs.len(), 2, "{runs:?}");
    let repo = tag_behind_head_repo();
    let (ok, printed) = run(repo.path(), &runs[0].0);
    assert!(!ok, "a real run stops: {printed:?}");
    assert_eq!(printed, runs[0].1, "{}", runs[0].0);
    let (ok, printed) = run(repo.path(), &runs[1].0);
    assert!(ok, "a dry run goes on: {printed:?}");
    assert_eq!(printed, runs[1].1, "{}", runs[1].0);
    assert_eq!(quoted_label_count(page, "Error"), 1);
    assert_eq!(quoted_label_count(page, "Warning"), 2);
}

#[test]
fn the_run_quoted_in_the_troubleshooting_docs_is_what_a_release_prints() {
    assert!(tool_on_path("git"), "this test runs git");
    let page = "advanced/troubleshooting.md";
    let runs = quoted_runs(page, "### Tag does not point at HEAD");
    assert_eq!(runs.len(), 1, "{runs:?}");
    let repo = tag_behind_head_repo();
    let (ok, printed) = run(repo.path(), &runs[0].0);
    assert!(!ok, "a real run stops: {printed:?}");
    assert_eq!(printed, runs[0].1, "{}", runs[0].0);
    let errors = quoted_label_count(page, "Error");
    let warnings = quoted_label_count(page, "Warning");
    assert_eq!((errors, warnings), (1, 0), "the lines the page quotes");
}
