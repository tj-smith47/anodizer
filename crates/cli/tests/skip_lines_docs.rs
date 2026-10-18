//! The skip lines the selection, custom publisher, milestone, announce and
//! release workflow pages quote are what a release prints, in a single
//! crate, a lockstep workspace and crates tagged on their own cadence.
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

use anodizer_core::test_helpers::docs_pages::{fenced_blocks, read_docs_page};

fn git(dir: &Path, args: &[&str]) {
    let out = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(dir).args(args);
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

/// A repository in `mode` with a release block on every crate, an announce
/// webhook, a milestone close and a custom publisher, each crate tagged at
/// HEAD.
fn repo(mode: &str) -> TempDir {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let crates: &[(&str, &str)] = match mode {
        "single" => &[("app", "v")],
        "lockstep" => &[("core", "v"), ("app", "v")],
        _ => &[("core", "core-v"), ("app", "app-v")],
    };
    let mut yaml = String::from("version: 2\nproject_name: proj\ncrates:\n");
    for (name, prefix) in crates {
        std::fs::create_dir_all(dir.join(format!("{name}/src"))).unwrap();
        std::fs::write(
            dir.join(format!("{name}/Cargo.toml")),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        )
        .unwrap();
        std::fs::write(dir.join(format!("{name}/src/main.rs")), "fn main() {}\n").unwrap();
        yaml.push_str(&format!(
            "  - name: {name}\n    path: {name}\n    tag_template: \"{prefix}{{{{ Version }}}}\"\n    release:\n      github: {{ owner: o, name: proj }}\n"
        ));
    }
    yaml.push_str(
        "announce:\n  webhook:\n    enabled: true\n    endpoint_url: \"http://127.0.0.1:1/hook\"\n    message_template: \"{{ .Tag }}\"\nmilestones:\n  - close: true\n    repo: { owner: o, name: proj }\npublishers:\n  - name: mirror\n    cmd: \"echo mirror\"\n",
    );
    let members: Vec<String> = crates.iter().map(|(n, _)| format!("\"{n}\"")).collect();
    std::fs::write(
        dir.join("Cargo.toml"),
        format!(
            "[workspace]\nmembers = [{}]\nresolver = \"2\"\n",
            members.join(", ")
        ),
    )
    .unwrap();
    std::fs::write(dir.join(".anodizer.yaml"), yaml).unwrap();
    std::fs::write(dir.join(".gitignore"), "dist/\n").unwrap();
    git(dir, &["init", "-q", "-b", "master"]);
    git(
        dir,
        &["remote", "add", "origin", "https://github.com/o/proj.git"],
    );
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "initial"]);
    let mut tags: Vec<String> = crates.iter().map(|(_, p)| format!("{p}0.1.0")).collect();
    tags.dedup();
    for tag in tags {
        git(dir, &["tag", &tag]);
    }
    tmp
}

/// The status lines `anodizer release --dry-run <extra>` prints in `dir`,
/// each without its bullet.
fn release_lines(dir: &Path, extra: &[&str]) -> Vec<String> {
    let out = Command::new(env!("CARGO_BIN_EXE_anodizer"))
        .args(["release", "--dry-run", "--skip=build,sign,sbom,preflight"])
        .args(extra)
        .current_dir(dir)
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
    assert!(out.status.success(), "release {extra:?} failed:\n{printed}");
    printed
        .lines()
        .map(|line| {
            let line = line.trim();
            line.strip_prefix("\u{2022} ").unwrap_or(line).to_string()
        })
        .collect()
}

/// The lines of the one ```text block that follows `marker` on `page`.
fn block_after(page: &str, marker: &str) -> Vec<String> {
    let (_, rest) = page.split_once(marker).expect("the page holds the marker");
    let block = fenced_blocks(rest)
        .into_iter()
        .next()
        .expect("a block follows the marker");
    assert_eq!(block.info, "text");
    block.body.lines().map(str::to_string).collect()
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

fn printed_once(lines: &[String], quoted: &str, case: &str) {
    let count = lines.iter().filter(|l| *l == quoted).count();
    assert_eq!(
        count, 1,
        "{case}: `{quoted}` printed {count} times:\n{lines:#?}"
    );
}

#[test]
fn the_skip_lines_quoted_in_the_docs_are_what_a_release_prints_in_every_config_mode() {
    let selecting = read_docs_page("publish/selecting-publishers.md");
    let implied = block_after(&selecting, "says which entry did it:");
    assert_eq!(implied.len(), 4, "{implied:#?}");
    let announce = read_docs_page("announce/_index.md");
    let nothing = block_after(&announce, "print one line and send nothing:");
    assert_eq!(nothing.len(), 1, "{nothing:#?}");
    let custom = inline_quotes(
        &read_docs_page("publish/custom-publishers.md"),
        "skipped custom publishers",
    );
    assert_eq!(custom.len(), 1, "{custom:#?}");
    let milestone = block_after(
        &read_docs_page("publish/milestones.md"),
        "## When the close runs",
    );
    assert_eq!(milestone.len(), 1, "{milestone:#?}");
    let workflow = read_docs_page("general/release-workflow.md");
    let prepare = inline_quotes(&workflow, "skipped ");
    assert_eq!(prepare.len(), 3, "{prepare:#?}");

    for mode in ["single", "lockstep", "per-crate"] {
        let repo = repo(mode);
        let dir = repo.path();

        let case = format!("{mode} --skip=release");
        let lines = release_lines(dir, &["--skip=release"]);
        printed_once(&lines, &implied[0], &case);
        printed_once(&lines, &nothing[0], &case);
        printed_once(&lines, &prepare[2], &case);
        assert!(
            !lines.iter().any(|l| l.starts_with("webhook")),
            "{case}: nothing is announced:\n{lines:#?}"
        );

        let case = format!("{mode} --skip=publish");
        let lines = release_lines(dir, &["--skip=publish"]);
        for quoted in &implied[1..] {
            printed_once(&lines, quoted, &case);
        }
        printed_once(&lines, &custom[0], &case);
        printed_once(&lines, &milestone[0], &case);

        let case = format!("{mode} --prepare");
        let lines = release_lines(dir, &["--prepare"]);
        for quoted in &prepare[..2] {
            printed_once(&lines, quoted, &case);
        }

        let case = format!("{mode} no skip");
        let lines = release_lines(dir, &[]);
        assert!(
            lines.iter().any(|l| l.starts_with("webhook")),
            "{case}: a released run announces:\n{lines:#?}"
        );
    }
}
