//! cargo decides the Cargo workspace a crate belongs to, and anodizer reads
//! that answer: a `[workspace.package].version` in a workspace above the
//! repository is the version cargo builds, and a layout cargo refuses stops
//! `tag` before anything is written, with cargo's own message.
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

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn package(dir: &Path, name: &str, version: &str) {
    write(
        &dir.join("Cargo.toml"),
        &format!("[package]\nname = \"{name}\"\n{version}\nedition = \"2021\"\n"),
    );
    write(&dir.join("src/main.rs"), "fn main() {}\n");
}

fn git(dir: &Path, args: &[&str]) {
    let mut all = vec!["-c", "user.name=Test", "-c", "user.email=test@example.com"];
    all.extend_from_slice(args);
    run_git(dir, &all);
}

fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.args(args).current_dir(dir);
            cmd
        },
        "git",
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Commit everything in `repo`, tag it, and commit a `feat:` change after
/// the tag.
fn commit_and_tag(repo: &Path, tags: &[&str], changed: &Path) {
    write(&repo.join(".gitignore"), "dist/\ntarget/\n");
    git(repo, &["init", "-q", "-b", "master"]);
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", "feat: first"]);
    for tag in tags {
        git(repo, &["tag", tag]);
    }
    write(changed, "fn main() { println!(\"changed\"); }\n");
    git(repo, &["commit", "-q", "-a", "-m", "feat: a change"]);
}

fn anodizer(cwd: &Path, args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_anodizer"))
        .args(args)
        .current_dir(cwd)
        .env("NO_COLOR", "1")
        .env_remove("GITHUB_TOKEN")
        .env_remove("GITHUB_ACTIONS")
        .env_remove("CI")
        .output()
        .unwrap();
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

const MODES: [&str; 3] = ["single crate", "lockstep", "per-crate"];

/// A repository at `<sup>/repo` whose crate `r` takes
/// `version.workspace = true` from `<sup>/Cargo.toml`, a workspace above the
/// repository that lists it, in one config mode.
fn workspace_above_the_repository(mode: &str) -> (TempDir, std::path::PathBuf) {
    let sup = TempDir::new().unwrap();
    let repo = sup.path().join("repo");
    let (members, config, tags, crate_dir): (&str, &str, &[&str], &str) = match mode {
        "single crate" => (
            "[\"repo\"]",
            "crates:\n  - name: r\n    path: .\n    tag_template: \"v{{ .Version }}\"\n    version_sync:\n      enabled: true\n",
            &["v2.0.0"],
            ".",
        ),
        "lockstep" => (
            "[\"repo/r\", \"repo/s\"]",
            "crates:\n  - name: r\n    path: r\n  - name: s\n    path: s\n",
            &["v2.0.0"],
            "r",
        ),
        "per-crate" => (
            "[\"repo/r\", \"repo/s\"]",
            "crates:\n  - name: r\n    path: r\n    tag_template: \"r-v{{ .Version }}\"\n  - name: s\n    path: s\n    tag_template: \"s-v{{ .Version }}\"\n",
            &["r-v2.0.0", "s-v1.0.0"],
            "r",
        ),
        other => panic!("no config mode {other}"),
    };
    write(
        &sup.path().join("Cargo.toml"),
        &format!(
            "[workspace]\nmembers = {members}\nresolver = \"2\"\n\n[workspace.package]\nversion = \"2.0.0\"\n"
        ),
    );
    package(&repo.join(crate_dir), "r", "version.workspace = true");
    if mode != "single crate" {
        let own = if mode == "per-crate" {
            "version = \"1.0.0\""
        } else {
            "version.workspace = true"
        };
        package(&repo.join("s"), "s", own);
    }
    write(&repo.join(".anodizer.yaml"), config);
    commit_and_tag(&repo, tags, &repo.join(crate_dir).join("src/main.rs"));
    (sup, repo)
}

/// The W1 layout: the version is the one cargo reads above the repository.
/// `bump` and `tag --crate r` refuse a bump the writeback cannot make
/// (`inherited_version_conflict`, naming 2.0.0), the snapshot finds the
/// binary cargo built under the workspace's own `target/`, and nothing is
/// written.
#[test]
fn a_workspace_above_the_repository_is_the_one_cargo_reads_in_every_config_mode() {
    assert!(
        tool_on_path("git") && tool_on_path("cargo"),
        "this test runs git and cargo"
    );
    for mode in MODES {
        let (_sup, repo) = workspace_above_the_repository(mode);
        let head = git_out(&repo, &["rev-parse", "HEAD"]);
        let refusal = "takes its version from [workspace.package].version (2.0.0) in Cargo.toml \
                       through `version.workspace = true`";

        let (ok, out) = anodizer(&repo, &["bump", "--crate", "r", "--dry-run"]);
        assert!(
            !ok && out.contains("cannot bump crate 'r'") && out.contains(refusal),
            "{mode}: {out}"
        );
        let (ok, out) = anodizer(&repo, &["tag", "--crate", "r", "--dry-run"]);
        assert!(
            !ok && out.contains("cannot tag crate 'r'") && out.contains(refusal),
            "{mode}: {out}"
        );

        let (ok, out) = anodizer(
            &repo,
            &[
                "release",
                "--snapshot",
                "--single-target",
                "--crate",
                "r",
                "--skip=sign,sbom,publish,announce,verify-release",
            ],
        );
        assert!(ok, "{mode}: {out}");
        assert!(out.contains("built r/r for"), "{mode}: {out}");
        assert_eq!(
            git_out(&repo, &["rev-parse", "HEAD"]),
            head,
            "{mode}: no commit"
        );
        assert_eq!(
            git_out(&repo, &["status", "--porcelain"]),
            "",
            "{mode}: the tree is clean"
        );
    }
}

/// A layout cargo refuses, in one config mode, and the crate `tag --crate`
/// names: a package below a workspace that does not list it (single crate),
/// a workspace listing a member that does not exist (lockstep), a package a
/// workspace neither lists nor excludes (per-crate).
fn layout_cargo_refuses(mode: &str) -> (TempDir, std::path::PathBuf, &'static str, &'static str) {
    let top = TempDir::new().unwrap();
    let (repo, name, message) = match mode {
        "single crate" => {
            write(
                &top.path().join("Cargo.toml"),
                "[workspace]\nmembers = [\"other\"]\nresolver = \"2\"\n",
            );
            package(&top.path().join("other"), "other", "version = \"0.1.0\"");
            let repo = top.path().join("n");
            package(&repo, "n", "version = \"1.0.0\"");
            write(
                &repo.join(".anodizer.yaml"),
                "crates:\n  - name: n\n    path: .\n    tag_template: \"v{{ .Version }}\"\n    version_sync:\n      enabled: true\n",
            );
            (
                repo,
                "n",
                "current package believes it's in a workspace when it's not",
            )
        }
        "lockstep" => {
            let repo = top.path().join("repo");
            write(
                &repo.join("Cargo.toml"),
                "[workspace]\nmembers = [\"a\", \"gone\"]\nresolver = \"2\"\n\n[workspace.package]\nversion = \"1.0.0\"\n",
            );
            package(&repo.join("a"), "a", "version.workspace = true");
            write(
                &repo.join(".anodizer.yaml"),
                "crates:\n  - name: a\n    path: a\n",
            );
            (repo, "a", "failed to load manifest for workspace member")
        }
        "per-crate" => {
            let repo = top.path().join("repo");
            write(
                &repo.join("Cargo.toml"),
                "[workspace]\nmembers = [\"a\"]\nresolver = \"2\"\n",
            );
            package(&repo.join("a"), "a", "version = \"1.0.0\"");
            package(&repo.join("b"), "b", "version = \"1.0.0\"");
            write(
                &repo.join(".anodizer.yaml"),
                "crates:\n  - name: a\n    path: a\n    tag_template: \"a-v{{ .Version }}\"\n    version_sync:\n      enabled: true\n  - name: b\n    path: b\n    tag_template: \"b-v{{ .Version }}\"\n    version_sync:\n      enabled: true\n",
            );
            (
                repo,
                "b",
                "current package believes it's in a workspace when it's not",
            )
        }
        other => panic!("no config mode {other}"),
    };
    write(
        &repo.join("Cargo.lock"),
        &format!("version = 4\n\n[[package]]\nname = \"{name}\"\nversion = \"1.0.0\"\n"),
    );
    let tags: &[&str] = match mode {
        "per-crate" => &["a-v1.0.0", "b-v1.0.0"],
        _ => &["v1.0.0"],
    };
    let crate_dir = match mode {
        "single crate" => repo.clone(),
        "lockstep" => repo.join("a"),
        _ => repo.join("b"),
    };
    commit_and_tag(&repo, tags, &crate_dir.join("src/main.rs"));
    (top, repo, name, message)
}

/// The W2 layout: `tag --crate` stops with cargo's message before any
/// write, so no bump commit and no tag exist and the tree is clean, and
/// `check config` reports the same refusal.
#[test]
fn a_layout_cargo_refuses_stops_tag_with_cargos_message_before_any_write_in_every_config_mode() {
    assert!(
        tool_on_path("git") && tool_on_path("cargo"),
        "this test runs git and cargo"
    );
    for mode in MODES {
        let (_top, repo, name, message) = layout_cargo_refuses(mode);
        let head = git_out(&repo, &["rev-parse", "HEAD"]);
        let tags = git_out(&repo, &["tag", "--list"]);

        let (ok, out) = anodizer(&repo, &["tag", "--crate", name]);
        assert!(!ok, "{mode}: {out}");
        assert!(
            out.contains(&format!("cannot tag crate '{name}'"))
                && out.contains("cargo cannot read the Cargo workspace of")
                && out.contains("cargo metadata --no-deps --offline --format-version 1")
                && out.contains(message),
            "{mode}: {out}"
        );
        assert_eq!(
            git_out(&repo, &["rev-parse", "HEAD"]),
            head,
            "{mode}: no bump commit"
        );
        assert_eq!(git_out(&repo, &["tag", "--list"]), tags, "{mode}: no tag");
        assert_eq!(
            git_out(&repo, &["status", "--porcelain"]),
            "",
            "{mode}: the tree is clean"
        );

        let (ok, out) = anodizer(&repo, &["check", "config"]);
        assert!(!ok && out.contains(message), "{mode}: {out}");

        let (ok, out) = anodizer(
            &repo,
            &["release", "--snapshot", "--single-target", "--crate", name],
        );
        assert!(
            !ok && out.contains(&format!("cannot release crate '{name}'")) && out.contains(message),
            "{mode}: {out}"
        );
        assert!(
            !repo.join("dist").exists(),
            "{mode}: the release stopped before any stage"
        );
    }
}
