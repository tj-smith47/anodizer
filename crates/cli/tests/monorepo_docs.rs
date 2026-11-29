//! The lines the monorepo page quotes inline for a workspace that skips
//! `publish` and `release` are what a release prints for that config.
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

use anodizer_core::test_helpers::docs_pages::read_docs_page;

fn git(dir: &Path, args: &[&str]) {
    let out = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com");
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

/// The page's two workspaces, `core` (crate `my-core`, the release owner)
/// skipping `publish` and `release`, and `cli` (crate `my-cli`), with a
/// source archive and a milestone close, each crate tagged at HEAD.
fn monorepo() -> TempDir {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    for name in ["my-core", "my-cli"] {
        std::fs::create_dir_all(dir.join(format!("crates/{name}/src"))).unwrap();
        std::fs::write(
            dir.join(format!("crates/{name}/Cargo.toml")),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        )
        .unwrap();
        std::fs::write(
            dir.join(format!("crates/{name}/src/main.rs")),
            "fn main() {}\n",
        )
        .unwrap();
    }
    std::fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/my-core\", \"crates/my-cli\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(
        dir.join(".anodizer.yaml"),
        r#"version: 2
project_name: mono
source:
  enabled: true
milestones:
  - close: true
workspaces:
  - name: core
    skip: [publish, release]
    crates:
      - name: my-core
        path: crates/my-core
        tag_template: "core-v{{ Version }}"
        release:
          github: { owner: acme, name: mono }
  - name: cli
    crates:
      - name: my-cli
        path: crates/my-cli
        tag_template: "v{{ Version }}"
        release:
          github: { owner: acme, name: mono }
"#,
    )
    .unwrap();
    git(dir, &["init", "-q", "-b", "master"]);
    git(
        dir,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/mono.git",
        ],
    );
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "initial"]);
    git(dir, &["tag", "core-v0.1.0"]);
    git(dir, &["tag", "v0.1.0"]);
    tmp
}

/// Every inline code span on `page` that starts with `prefix`.
fn inline_quotes(page: &str, prefix: &str) -> Vec<String> {
    page.split('`')
        .skip(1)
        .step_by(2)
        .filter(|span| span.starts_with(prefix))
        .map(str::to_string)
        .collect()
}

#[test]
fn the_lines_quoted_inline_in_the_monorepo_docs_are_what_a_release_prints() {
    let page = read_docs_page("advanced/monorepo.md");
    let repo = monorepo();
    let out = anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
        .git_remotes_refused()
        .github_api_refused()
        .args(["release", "--dry-run", "--skip=build,sign,sbom,preflight"])
        .current_dir(repo.path())
        .env("NO_COLOR", "1")
        .env("GITHUB_TOKEN", "ghp_x")
        .env_remove("GITHUB_ACTIONS")
        .env_remove("CI")
        .output()
        .unwrap();
    let printed = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "release --dry-run failed:\n{printed}");
    let lines: Vec<&str> = printed
        .lines()
        .map(|line| {
            let line = line.trim();
            line.strip_prefix("\u{2022} ")
                .or_else(|| line.strip_prefix("Warning "))
                .unwrap_or(line)
        })
        .collect();
    for prefix in [
        "skipped milestone close for crate",
        "no release in this run uploads",
    ] {
        let quoted = inline_quotes(&page, prefix);
        assert_eq!(quoted.len(), 1, "quotes starting {prefix:?}: {quoted:?}");
        let printed_count = lines.iter().filter(|l| **l == quoted[0]).count();
        assert_eq!(
            printed_count, 1,
            "`{}` printed {printed_count} times:\n{printed}",
            quoted[0]
        );
    }
}
