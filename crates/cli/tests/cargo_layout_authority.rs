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
    // CI workflows set CARGO_TERM_COLOR=always; a cargo message quoted into
    // a refusal must still read as plain text there.
    let out = anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
        .args(args)
        .current_dir(cwd)
        .env("NO_COLOR", "1")
        .env("CARGO_TERM_COLOR", "always")
        .env_remove("GITHUB_TOKEN")
        .env_remove("GITHUB_ACTIONS")
        .env_remove("CI")
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !text.contains('\u{1b}'),
        "{args:?} printed an escape code: {text:?}"
    );
    (out.status.success(), text)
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
        // The workspace manifest is outside the repository, so it is named
        // whole from any directory, in the canonical spelling cargo reports;
        // the member manifest is named as the config's directory reads it,
        // or from another directory joined under the config's directory as
        // `-f` spelled it (`/var/…` on macOS, where cargo says `/private/var/…`).
        let real_repo = anodizer_core::path_util::canonicalize(&repo).unwrap();
        let outer = real_repo.parent().unwrap().join("Cargo.toml");
        let member_rel = match mode {
            "single crate" => "Cargo.toml".to_string(),
            _ => "r/Cargo.toml".to_string(),
        };
        let member_abs = member_rel.split('/').fold(repo.clone(), |p, c| p.join(c));
        let config = repo.join(".anodizer.yaml");
        let elsewhere = TempDir::new().unwrap();
        for (cwd, member, prefix) in [
            (repo.as_path(), member_rel.clone(), vec![]),
            (
                elsewhere.path(),
                member_abs.display().to_string(),
                vec!["-f".to_string(), config.display().to_string()],
            ),
        ] {
            let refusal = format!(
                "{member} takes its version from [workspace.package].version (2.0.0) in {} \
                 through `version.workspace = true`",
                outer.display()
            );
            for verb in ["bump", "tag"] {
                let mut args: Vec<&str> = prefix.iter().map(String::as_str).collect();
                args.extend([verb, "--crate", "r", "--dry-run"]);
                let (ok, out) = anodizer(cwd, &args);
                assert!(
                    !ok && out.contains(&format!("cannot {verb} crate 'r'"))
                        && out.contains(&refusal),
                    "{mode} from {}: {refusal}\n{out}",
                    cwd.display()
                );
            }
        }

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

/// A layout cargo reads, in one config mode, with a committed `Cargo.lock`,
/// and the crate `tag --crate` names.
fn a_layout_cargo_reads(mode: &str) -> (TempDir, std::path::PathBuf, &'static str) {
    let top = TempDir::new().unwrap();
    let repo = top.path().join("repo");
    let (name, config, tags, crate_dir): (&str, &str, &[&str], std::path::PathBuf) = match mode {
        "single crate" => {
            package(&repo, "n", "version = \"1.0.0\"");
            (
                "n",
                "crates:\n  - name: n\n    path: .\n    tag_template: \"v{{ .Version }}\"\n    version_sync:\n      enabled: true\n",
                &["v1.0.0"],
                repo.clone(),
            )
        }
        "lockstep" => {
            write(
                &repo.join("Cargo.toml"),
                "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n\n[workspace.package]\nversion = \"1.0.0\"\n",
            );
            package(&repo.join("a"), "a", "version.workspace = true");
            package(&repo.join("b"), "b", "version.workspace = true");
            (
                "a",
                "crates:\n  - name: a\n    path: a\n  - name: b\n    path: b\n",
                &["v1.0.0"],
                repo.join("a"),
            )
        }
        "per-crate" => {
            write(
                &repo.join("Cargo.toml"),
                "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n",
            );
            package(&repo.join("a"), "a", "version = \"1.0.0\"");
            package(&repo.join("b"), "b", "version = \"1.0.0\"");
            (
                "b",
                "crates:\n  - name: a\n    path: a\n    tag_template: \"a-v{{ .Version }}\"\n    version_sync:\n      enabled: true\n  - name: b\n    path: b\n    tag_template: \"b-v{{ .Version }}\"\n    version_sync:\n      enabled: true\n",
                &["a-v1.0.0", "b-v1.0.0"],
                repo.join("b"),
            )
        }
        other => panic!("no config mode {other}"),
    };
    write(&repo.join(".anodizer.yaml"), config);
    write(
        &repo.join("Cargo.lock"),
        &format!("version = 4\n\n[[package]]\nname = \"{name}\"\nversion = \"1.0.0\"\n"),
    );
    commit_and_tag(&repo, tags, &crate_dir.join("src/main.rs"));
    (top, repo, name)
}

/// A `cargo update` that fails after the version writeback stops `tag`
/// with cargo's message, and every manifest the writeback rewrote is put
/// back and named: no bump commit, no tag, a clean tree.
#[test]
fn a_refused_lock_refresh_puts_back_every_rewritten_file_in_every_config_mode() {
    assert!(
        tool_on_path("git") && tool_on_path("cargo"),
        "this test runs git and cargo"
    );
    for mode in MODES {
        let (_top, repo, name) = a_layout_cargo_reads(mode);
        let tools = anodizer_core::test_helpers::fake_tool::FakeToolDir::new();
        tools
            .tool("cargo")
            .stderr("error: the lock refresh was refused\n")
            .exit(101)
            .install();
        let path = std::env::join_paths(
            std::iter::once(tools.bin_dir().to_path_buf())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let head = git_out(&repo, &["rev-parse", "HEAD"]);
        let tags = git_out(&repo, &["tag", "--list"]);

        let args: &[&str] = match mode {
            "per-crate" => &["tag", "--crate", name],
            _ => &["tag"],
        };
        let out =
            anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
                .args(args)
                .current_dir(&repo)
                .env("PATH", &path)
                .env("NO_COLOR", "1")
                .env_remove("GITHUB_TOKEN")
                .env_remove("GITHUB_ACTIONS")
                .env_remove("CI")
                .output()
                .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!out.status.success(), "{mode}: {text}");
        assert!(
            tools.was_called("cargo"),
            "{mode}: the refresh ran the stub: {text}"
        );
        let rewritten = match mode {
            "single crate" => "Cargo.toml",
            "lockstep" => "Cargo.toml",
            _ => "b/Cargo.toml",
        };
        assert!(
            text.contains("the lock refresh was refused")
                && text.contains("the run put back each file it wrote as it found it: ")
                && text.contains(rewritten),
            "{mode}: {text}"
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
    }
}

/// cargo is asked for a workspace once per process, not once per crate or
/// per check: `check config` on a lockstep workspace of ten crates runs
/// `cargo metadata` at most eleven times (here once), counted through a
/// `$CARGO` that logs each call and runs the real cargo.
#[cfg(unix)]
#[test]
fn check_config_asks_cargo_for_a_ten_crate_workspace_at_most_once_per_crate_and_once_more() {
    assert!(
        tool_on_path("git") && tool_on_path("cargo"),
        "this test runs git and cargo"
    );
    let top = TempDir::new().unwrap();
    let repo = top.path().join("repo");
    let names: Vec<String> = (0..10).map(|i| format!("c{i}")).collect();
    write(
        &repo.join("Cargo.toml"),
        &format!(
            "[workspace]\nmembers = [{}]\nresolver = \"2\"\n\n[workspace.package]\nversion = \"1.0.0\"\n",
            names
                .iter()
                .map(|n| format!("\"{n}\""))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    );
    let mut config = "crates:\n".to_string();
    for name in &names {
        package(&repo.join(name), name, "version.workspace = true");
        config.push_str(&format!("  - name: {name}\n    path: {name}\n"));
    }
    write(&repo.join(".anodizer.yaml"), &config);
    commit_and_tag(&repo, &["v1.0.0"], &repo.join("c0/src/main.rs"));

    let real = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let log = top.path().join("calls.log");
    let wrapper = top.path().join("cargo-wrapper");
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &wrapper,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec '{real}' \"$@\"\n",
            log.display()
        ),
    );
    let out = anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
        .args(["check", "config"])
        .current_dir(&repo)
        .env("CARGO", &wrapper)
        .env("NO_COLOR", "1")
        .env_remove("GITHUB_TOKEN")
        .env_remove("GITHUB_ACTIONS")
        .env_remove("CI")
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{text}");
    let calls = std::fs::read_to_string(&log).unwrap_or_default();
    let metadata = calls.lines().filter(|l| l.starts_with("metadata ")).count();
    assert!(
        (1..=names.len() + 1).contains(&metadata),
        "{metadata} cargo metadata calls:\n{calls}\n{text}"
    );
}

/// monorepo.md quotes the refusal `tag` prints for a lockstep workspace
/// whose `members` names a directory that does not exist, the repository
/// written as `/home/me/work/repo`. The OS error text is the Unix one.
#[cfg(unix)]
#[test]
fn the_layout_refusal_quoted_in_the_monorepo_docs_is_what_tag_prints() {
    assert!(
        tool_on_path("git") && tool_on_path("cargo"),
        "this test runs git and cargo"
    );
    let (_top, repo, _, _) = layout_cargo_refuses("lockstep");
    let (ok, out) = anodizer(&repo, &["tag"]);
    assert!(!ok, "{out}");
    let mut printed = out.clone();
    for root in [
        anodizer_core::path_util::canonicalize(&repo).unwrap(),
        repo.clone(),
    ] {
        printed = printed.replace(&root.display().to_string(), "/home/me/work/repo");
    }
    let page = anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/monorepo.md");
    let start = page
        .find("$ anodizer tag\n       Error cannot tag crate 'a'\n")
        .expect("monorepo.md quotes the layout refusal");
    let block = &page[start + "$ anodizer tag\n".len()..];
    let block = &block[..block.find("\n```").unwrap()];
    assert_eq!(
        printed.trim_end(),
        block,
        "monorepo.md quotes what tag prints"
    );
}
