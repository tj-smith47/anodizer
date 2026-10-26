//! A version writeback stages only what git tracks, commits only the files
//! it wrote, and when it stops before its commit puts back exactly the files
//! it wrote and their index entries, whatever the operator had staged.
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

mod common;
use common::*;

use anodizer_core::test_helpers::fake_tool::FakeToolDir;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

const MODES: [&str; 3] = ["single crate", "lockstep", "per-crate"];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Lock {
    Tracked,
    Ignored,
    Untracked,
    Absent,
}

const LOCKS: [Lock; 4] = [Lock::Tracked, Lock::Ignored, Lock::Untracked, Lock::Absent];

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

/// A repository at `<top>/repo` in one config mode, its project (the config
/// and the Cargo workspace) at `<repo>/<sub>`, with the lockfile in `lock`
/// state. Returns the repository, the project directory and the crate
/// `tag --crate` names.
fn fixture(mode: &str, lock: Lock, sub: &str) -> (TempDir, PathBuf, PathBuf, &'static str) {
    let top = TempDir::new().unwrap();
    let repo = top.path().join("repo");
    let proj = if sub.is_empty() {
        repo.clone()
    } else {
        repo.join(sub)
    };
    let (name, config, tags, crate_dir): (&str, &str, &[&str], PathBuf) = match mode {
        "single crate" => {
            package(&proj, "n", "version = \"1.0.0\"");
            (
                "n",
                "crates:\n  - name: n\n    path: .\n    tag_template: \"v{{ .Version }}\"\n    version_sync:\n      enabled: true\n",
                &["v1.0.0"],
                proj.clone(),
            )
        }
        "lockstep" => {
            write(
                &proj.join("Cargo.toml"),
                "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n\n[workspace.package]\nversion = \"1.0.0\"\n",
            );
            package(&proj.join("a"), "a", "version.workspace = true");
            package(&proj.join("b"), "b", "version.workspace = true");
            (
                "a",
                "crates:\n  - name: a\n    path: a\n  - name: b\n    path: b\n",
                &["v1.0.0"],
                proj.join("a"),
            )
        }
        "per-crate" => {
            write(
                &proj.join("Cargo.toml"),
                "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n",
            );
            package(&proj.join("a"), "a", "version = \"1.0.0\"");
            package(&proj.join("b"), "b", "version = \"1.0.0\"");
            (
                "b",
                "crates:\n  - name: a\n    path: a\n    tag_template: \"a-v{{ .Version }}\"\n    version_sync:\n      enabled: true\n  - name: b\n    path: b\n    tag_template: \"b-v{{ .Version }}\"\n    version_sync:\n      enabled: true\n",
                &["a-v1.0.0", "b-v1.0.0"],
                proj.join("b"),
            )
        }
        other => panic!("no config mode {other}"),
    };
    write(&proj.join(".anodizer.yaml"), config);
    let ignore = if lock == Lock::Ignored {
        "dist/\ntarget/\nCargo.lock\n"
    } else {
        "dist/\ntarget/\n"
    };
    write(&repo.join(".gitignore"), ignore);
    write(&repo.join("notes.txt"), "notes\n");
    let lock_text = format!("version = 4\n\n[[package]]\nname = \"{name}\"\nversion = \"1.0.0\"\n");
    if matches!(lock, Lock::Tracked | Lock::Ignored) {
        write(&proj.join("Cargo.lock"), &lock_text);
    }
    run_git(&repo, &["init", "-q", "-b", "master"]);
    run_git(&repo, &["config", "user.name", "Test"]);
    run_git(&repo, &["config", "user.email", "test@example.com"]);
    run_git(&repo, &["add", "-A"]);
    run_git(&repo, &["commit", "-q", "-m", "feat: first"]);
    for tag in tags {
        run_git(&repo, &["tag", tag]);
    }
    write(
        &crate_dir.join("src/main.rs"),
        "fn main() { println!(\"changed\"); }\n",
    );
    run_git(&repo, &["commit", "-q", "-a", "-m", "feat: a change"]);
    if lock == Lock::Untracked {
        write(&proj.join("Cargo.lock"), &lock_text);
    }
    (top, repo, proj, name)
}

fn tag_args(mode: &str, name: &str) -> Vec<String> {
    match mode {
        "per-crate" => vec!["tag".into(), "--crate".into(), name.into()],
        _ => vec!["tag".into()],
    }
}

fn anodizer_command(
    cwd: &Path,
    args: &[String],
    path: Option<&std::ffi::OsStr>,
) -> anodizer_core::test_helpers::network_guard::Offline {
    let mut cmd =
        anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"));
    cmd.args(args)
        .current_dir(cwd)
        .env("NO_COLOR", "1")
        .env_remove("GITHUB_TOKEN")
        .env_remove("GITHUB_ACTIONS")
        .env_remove("CI");
    if let Some(path) = path {
        cmd.env("PATH", path);
    }
    cmd
}

fn anodizer(cwd: &Path, args: &[String], path: Option<&std::ffi::OsStr>) -> (bool, String) {
    let out = anodizer_command(cwd, args, path).output().unwrap();
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

/// `PATH` with the stub directory in front.
fn path_with(tools: &FakeToolDir) -> std::ffi::OsString {
    std::env::join_paths(
        std::iter::once(tools.bin_dir().to_path_buf())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap()
}

/// A `cargo` that rewrites `Cargo.lock` and refuses.
fn refusing_cargo() -> (FakeToolDir, std::ffi::OsString) {
    let tools = FakeToolDir::new();
    tools
        .tool("cargo")
        .creates("Cargo.lock", "clobbered by the refused refresh\n")
        .stderr("error: the lock refresh was refused\n")
        .exit(101)
        .install();
    let path = path_with(&tools);
    (tools, path)
}

/// The tree as git sees it: the status, the index and every file's bytes
/// outside `.git`.
type TreeState = (String, String, Vec<(String, Vec<u8>)>);

fn tree_state(repo: &Path) -> TreeState {
    let files = walk_files(repo)
        .into_iter()
        .filter(|(rel, _)| !rel.starts_with(".git/"))
        .map(|(rel, path)| (rel, std::fs::read(path).unwrap()))
        .collect();
    (
        git_out(repo, &["status", "--porcelain", "--ignored"]),
        git_out(repo, &["ls-files", "-s"]),
        files,
    )
}

/// A tag run stages the lockfile only when git tracks it: an ignored or
/// untracked lockfile is refreshed and left out of the bump commit, and a
/// repository with none gets none.
#[test]
fn the_lockfile_rides_in_the_bump_commit_only_when_git_tracks_it_in_every_config_mode() {
    assert!(
        tool_on_path("git") && tool_on_path("cargo"),
        "this test runs git and cargo"
    );
    for mode in MODES {
        for lock in LOCKS {
            let (_top, repo, proj, name) = fixture(mode, lock, "");
            let head = git_out(&repo, &["rev-parse", "HEAD"]);
            let (ok, text) = anodizer(&proj, &tag_args(mode, name), None);
            assert!(ok, "{mode} {lock:?}: {text}");
            assert_ne!(
                git_out(&repo, &["rev-parse", "HEAD"]),
                head,
                "{mode} {lock:?}: a bump commit"
            );
            let committed = git_out(&repo, &["show", "--name-only", "--pretty=format:", "HEAD"]);
            assert_eq!(
                committed.lines().any(|l| l == "Cargo.lock"),
                lock == Lock::Tracked,
                "{mode} {lock:?}: {committed}"
            );
            let status = git_out(&repo, &["status", "--porcelain"]);
            let expected = if lock == Lock::Untracked {
                "?? Cargo.lock"
            } else {
                ""
            };
            assert_eq!(status, expected, "{mode} {lock:?}: the tree after the run");
            let lockfile = proj.join("Cargo.lock");
            if lock == Lock::Absent {
                assert!(!lockfile.exists(), "{mode}: no lockfile is created");
            } else {
                let text = std::fs::read_to_string(&lockfile).unwrap();
                assert!(
                    text.contains("version = \"1.1.0\""),
                    "{mode} {lock:?}: refreshed: {text}"
                );
            }
        }
    }
}

/// A refused lock refresh leaves the tree, the index, HEAD and the tags as
/// the run found them, whatever git thinks of the lockfile, and names the
/// failure first with the put-back note under it.
#[test]
fn a_refused_lock_refresh_leaves_the_tree_as_it_was_in_every_lock_state_and_config_mode() {
    assert!(tool_on_path("git"), "this test runs git");
    for mode in MODES {
        for lock in LOCKS {
            let (_top, repo, proj, name) = fixture(mode, lock, "");
            let (tools, path) = refusing_cargo();
            let head = git_out(&repo, &["rev-parse", "HEAD"]);
            let tags = git_out(&repo, &["tag", "--list"]);
            let before = tree_state(&repo);
            let (ok, text) = anodizer(&proj, &tag_args(mode, name), Some(&path));
            if lock == Lock::Absent {
                assert!(ok, "{mode}: no lockfile, no refresh: {text}");
                assert!(!tools.was_called("cargo"), "{mode}: {text}");
                continue;
            }
            assert!(!ok, "{mode} {lock:?}: {text}");
            assert!(tools.was_called("cargo"), "{mode} {lock:?}: {text}");
            assert_eq!(tree_state(&repo), before, "{mode} {lock:?}: {text}");
            assert_eq!(
                git_out(&repo, &["rev-parse", "HEAD"]),
                head,
                "{mode} {lock:?}"
            );
            assert_eq!(git_out(&repo, &["tag", "--list"]), tags, "{mode} {lock:?}");
            let failure = text
                .find("the lock refresh was refused")
                .unwrap_or_else(|| panic!("{mode} {lock:?}: {text}"));
            let note = text
                .find("the run put back each file it wrote as it found it: ")
                .unwrap_or_else(|| panic!("{mode} {lock:?}: {text}"));
            assert!(
                failure < note,
                "{mode} {lock:?}: the failure is the headline: {text}"
            );
            assert!(
                text[note..].contains("Cargo.lock"),
                "{mode} {lock:?}: {text}"
            );
        }
    }
}

/// A file the operator staged before the run stays staged and out of the
/// bump commit; when a pre-commit hook refuses the commit, the operator's
/// partial staging comes back exactly.
#[test]
fn the_bump_commit_holds_only_the_writeback_and_a_refused_commit_gives_the_staging_back_in_every_config_mode()
 {
    assert!(
        tool_on_path("git") && tool_on_path("cargo"),
        "this test runs git and cargo"
    );
    for mode in MODES {
        for refuse in [false, true] {
            let (_top, repo, proj, name) = fixture(mode, Lock::Tracked, "");
            write(&repo.join("notes.txt"), "staged\n");
            run_git(&repo, &["add", "notes.txt"]);
            write(&repo.join("notes.txt"), "worktree\n");
            if refuse {
                let hook = repo.join(".git/hooks/pre-commit");
                let script = "#!/bin/sh\necho 'pre-commit: refused' >&2\nexit 1\n";
                #[cfg(unix)]
                anodizer_core::test_helpers::fake_tool::write_executable_script(&hook, script);
                #[cfg(not(unix))]
                write(&hook, script);
            }
            let head = git_out(&repo, &["rev-parse", "HEAD"]);
            let before = tree_state(&repo);
            let (ok, text) = anodizer(&proj, &tag_args(mode, name), None);
            if refuse {
                assert!(!ok, "{mode}: {text}");
                assert!(text.contains("pre-commit: refused"), "{mode}: {text}");
                assert_eq!(tree_state(&repo), before, "{mode}: {text}");
                assert_eq!(git_out(&repo, &["rev-parse", "HEAD"]), head, "{mode}");
            } else {
                assert!(ok, "{mode}: {text}");
                let committed =
                    git_out(&repo, &["show", "--name-only", "--pretty=format:", "HEAD"]);
                assert!(!committed.contains("notes.txt"), "{mode}: {committed}");
                assert_eq!(
                    git_out(&repo, &["diff", "--cached", "--name-only"]),
                    "notes.txt",
                    "{mode}: the operator's staging stays"
                );
                assert_eq!(
                    std::fs::read_to_string(repo.join("notes.txt")).unwrap(),
                    "worktree\n"
                );
            }
        }
    }
}

/// The put-back note names each file from where the operator typed: from a
/// project below the checkout's top, relative to the project; with `-f`
/// from `/`, whole.
#[test]
fn the_put_back_note_names_each_file_from_where_the_operator_typed_in_every_config_mode() {
    assert!(tool_on_path("git"), "this test runs git");
    let root = std::path::absolute("/").unwrap();
    for mode in MODES {
        for from_root in [false, true] {
            let (_top, repo, proj, name) = fixture(mode, Lock::Tracked, "proj");
            let (_tools, path) = refusing_cargo();
            let (ok, text) = if from_root {
                let mut args = vec![
                    "-f".to_string(),
                    proj.join(".anodizer.yaml").display().to_string(),
                ];
                args.extend(tag_args(mode, name));
                anodizer(&root, &args, Some(&path))
            } else {
                anodizer(&proj, &tag_args(mode, name), Some(&path))
            };
            assert!(!ok, "{mode}: {text}");
            let line = text
                .lines()
                .find(|l| l.contains("the run put back each file it wrote"))
                .unwrap_or_else(|| panic!("{mode}: {text}"));
            let lock = if from_root {
                proj.join("Cargo.lock").display().to_string()
            } else {
                "Cargo.lock".to_string()
            };
            let listed = line
                .split_once("found it: ")
                .map(|(_, l)| l.split(", ").map(str::to_string).collect::<Vec<_>>())
                .unwrap_or_default();
            assert!(
                listed.contains(&lock),
                "{mode} from_root={from_root}: {line}"
            );
            assert_eq!(git_out(&repo, &["status", "--porcelain"]), "", "{mode}");
        }
    }
}

/// A run ended by SIGTERM while `cargo update` runs puts back every file
/// the writeback had written.
#[cfg(unix)]
#[test]
fn a_run_ended_by_a_signal_puts_back_what_the_writeback_wrote_in_every_config_mode() {
    use std::time::{Duration, Instant};
    assert!(tool_on_path("git"), "this test runs git");
    for mode in MODES {
        let (_top, repo, proj, name) = fixture(mode, Lock::Tracked, "");
        let tools = FakeToolDir::new();
        tools
            .tool("cargo")
            .creates("Cargo.lock", "clobbered by the refresh\n")
            .sleeps(60)
            .install();
        let path = path_with(&tools);
        let before = tree_state(&repo);
        let head = git_out(&repo, &["rev-parse", "HEAD"]);
        let mut guarded = anodizer_command(&proj, &tag_args(mode, name), Some(&path));
        let child = guarded
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !tools.was_called("cargo") {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "{mode}: cargo never ran"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        let status = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
        let out = child.wait_with_output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!out.status.success(), "{mode}: {text}");
        assert!(
            started.elapsed() < Duration::from_secs(50),
            "{mode}: the run ended at the signal"
        );
        assert_eq!(tree_state(&repo), before, "{mode}: {text}");
        assert_eq!(git_out(&repo, &["rev-parse", "HEAD"]), head, "{mode}");
        assert!(
            text.contains("the run put back each file it wrote"),
            "{mode}: {text}"
        );
    }
}

fn bump_args(mode: &str, name: &str) -> Vec<String> {
    let mut args: Vec<String> = ["bump", "patch", "-y", "--commit"]
        .map(String::from)
        .to_vec();
    match mode {
        "per-crate" => args.extend(["-p".to_string(), name.to_string()]),
        "lockstep" => args.push("--workspace".to_string()),
        _ => {}
    }
    args
}

/// Adds `extra` to the project's config and commits it.
fn enroll(repo: &Path, proj: &Path, extra: &str) {
    let config = proj.join(".anodizer.yaml");
    let text = std::fs::read_to_string(&config).unwrap();
    write(&config, &format!("{text}{extra}"));
    run_git(repo, &["commit", "-q", "-a", "-m", "chore: enroll"]);
}

/// `bump --commit` refreshes the lockfile in every state git can hold it in
/// and commits it only when git tracks it, as `tag` does.
#[test]
fn bump_commits_the_lockfile_only_when_git_tracks_it_in_every_config_mode() {
    assert!(
        tool_on_path("git") && tool_on_path("cargo"),
        "this test runs git and cargo"
    );
    for mode in MODES {
        for lock in LOCKS {
            let (_top, repo, proj, name) = fixture(mode, lock, "");
            let head = git_out(&repo, &["rev-parse", "HEAD"]);
            let mut args = bump_args(mode, name);
            if lock == Lock::Untracked {
                // `bump` counts an untracked file as a dirty tree.
                args.push("--allow-dirty".to_string());
            }
            let (ok, text) = anodizer(&proj, &args, None);
            assert!(ok, "{mode} {lock:?}: {text}");
            assert_ne!(
                git_out(&repo, &["rev-parse", "HEAD"]),
                head,
                "{mode} {lock:?}: {text}"
            );
            let committed = git_out(&repo, &["show", "--name-only", "--pretty=format:", "HEAD"]);
            assert_eq!(
                committed.lines().any(|l| l == "Cargo.lock"),
                lock == Lock::Tracked,
                "{mode} {lock:?}: {committed}"
            );
            let expected = if lock == Lock::Untracked {
                "?? Cargo.lock"
            } else {
                ""
            };
            assert_eq!(
                git_out(&repo, &["status", "--porcelain"]),
                expected,
                "{mode} {lock:?}: {text}"
            );
            let lockfile = proj.join("Cargo.lock");
            if lock == Lock::Absent {
                assert!(!lockfile.exists(), "{mode}: no lockfile is created");
            } else {
                let lock_text = std::fs::read_to_string(&lockfile).unwrap();
                assert!(
                    lock_text.contains("version = \"1.0.1\""),
                    "{mode} {lock:?}: refreshed: {lock_text}"
                );
            }
        }
    }
}

/// A version file whose name holds `[`, `*` or `?` is committed alone: a
/// sibling the brackets would match as a glob keeps the operator's
/// unstaged edit and stays out of the bump commit.
#[test]
fn a_version_file_named_like_a_glob_is_committed_alone_in_every_config_mode() {
    assert!(
        tool_on_path("git") && tool_on_path("cargo"),
        "this test runs git and cargo"
    );
    for mode in MODES {
        let (_top, repo, proj, name) = fixture(mode, Lock::Tracked, "");
        write(&proj.join("site/[v]/version.txt"), "1.0.0\n");
        write(&proj.join("site/v/version.txt"), "1.0.0\n");
        run_git(&repo, &["add", "site"]);
        enroll(&repo, &proj, "version_files:\n  - site/[v]/version.txt\n");
        write(
            &proj.join("site/v/version.txt"),
            "1.0.0\nan edit of the operator\n",
        );
        let (ok, text) = anodizer(&proj, &tag_args(mode, name), None);
        assert!(ok, "{mode}: {text}");
        let committed = git_out(&repo, &["show", "--name-only", "--pretty=format:", "HEAD"]);
        assert!(
            committed.lines().any(|l| l == "site/[v]/version.txt"),
            "{mode}: {committed}"
        );
        assert!(
            !committed.lines().any(|l| l == "site/v/version.txt"),
            "{mode}: {committed}"
        );
        assert_eq!(
            std::fs::read_to_string(proj.join("site/[v]/version.txt")).unwrap(),
            "1.1.0\n",
            "{mode}"
        );
        assert_eq!(
            std::fs::read_to_string(proj.join("site/v/version.txt")).unwrap(),
            "1.0.0\nan edit of the operator\n",
            "{mode}"
        );
        assert_eq!(
            git_out(&repo, &["status", "--porcelain"]),
            "M site/v/version.txt",
            "{mode}"
        );
    }
}

/// An enrolled version file git does not track yet is rewritten and
/// committed with the bump; an untracked `Cargo.lock` is not.
#[test]
fn an_untracked_version_file_rides_in_the_bump_commit_and_an_untracked_lockfile_does_not_in_every_config_mode()
 {
    assert!(
        tool_on_path("git") && tool_on_path("cargo"),
        "this test runs git and cargo"
    );
    for mode in MODES {
        let (_top, repo, proj, name) = fixture(mode, Lock::Untracked, "");
        enroll(&repo, &proj, "version_files:\n  - docs/install.md\n");
        write(&proj.join("docs/install.md"), "install 1.0.0\n");
        let (ok, text) = anodizer(&proj, &tag_args(mode, name), None);
        assert!(ok, "{mode}: {text}");
        let committed = git_out(&repo, &["show", "--name-only", "--pretty=format:", "HEAD"]);
        assert!(
            committed.lines().any(|l| l == "docs/install.md"),
            "{mode}: {committed}"
        );
        assert!(
            !committed.lines().any(|l| l == "Cargo.lock"),
            "{mode}: {committed}"
        );
        assert_eq!(
            git_out(&repo, &["status", "--porcelain"]),
            "?? Cargo.lock",
            "{mode}"
        );
        assert_eq!(
            std::fs::read_to_string(proj.join("docs/install.md")).unwrap(),
            "install 1.1.0\n",
            "{mode}"
        );
    }
}

/// A manifest the writeback rewrites that already held the operator's
/// staged and unstaged edits stops the run before the commit: the commit
/// would carry those edits. The tree, the index, HEAD and the tags are put
/// back as the run found them.
#[test]
fn a_manifest_with_uncommitted_edits_stops_the_bump_commit_and_is_put_back_in_every_config_mode() {
    assert!(
        tool_on_path("git") && tool_on_path("cargo"),
        "this test runs git and cargo"
    );
    for mode in MODES {
        let (_top, repo, proj, name) = fixture(mode, Lock::Tracked, "");
        let manifest = match mode {
            "per-crate" => proj.join("b/Cargo.toml"),
            _ => proj.join("Cargo.toml"),
        };
        let text = std::fs::read_to_string(&manifest).unwrap();
        write(&manifest, &format!("{text}# staged by the operator\n"));
        run_git(&repo, &["add", "-A"]);
        write(
            &manifest,
            &format!("{text}# staged by the operator\n# and an unstaged line\n"),
        );
        let head = git_out(&repo, &["rev-parse", "HEAD"]);
        let tags = git_out(&repo, &["tag", "--list"]);
        let before = tree_state(&repo);
        let (ok, out) = anodizer(&proj, &tag_args(mode, name), None);
        assert!(!ok, "{mode}: {out}");
        assert!(
            out.contains("the bump commit would carry edits the run did not make"),
            "{mode}: {out}"
        );
        assert!(out.contains("Cargo.toml"), "{mode}: {out}");
        assert_eq!(tree_state(&repo), before, "{mode}: {out}");
        assert_eq!(git_out(&repo, &["rev-parse", "HEAD"]), head, "{mode}");
        assert_eq!(git_out(&repo, &["tag", "--list"]), tags, "{mode}");
    }
}

/// A run ended by SIGTERM while git stages the bump commit (the writeback
/// has written and recorded every file) puts back every file and its index
/// entry.
#[cfg(unix)]
#[test]
fn a_run_ended_by_a_signal_while_it_stages_the_commit_puts_everything_back_in_every_config_mode() {
    use std::time::{Duration, Instant};
    assert!(
        tool_on_path("git") && tool_on_path("cargo"),
        "this test runs git and cargo"
    );
    let real_git = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join("git"))
        .find(|p| p.is_file())
        .unwrap();
    for mode in MODES {
        let (_top, repo, proj, name) = fixture(mode, Lock::Tracked, "");
        let bin = TempDir::new().unwrap();
        let mark = bin.path().join("staging");
        anodizer_core::test_helpers::fake_tool::write_executable_script(
            &bin.path().join("git"),
            &format!(
                "#!/bin/sh\nfor a in \"$@\"; do\n  if [ \"$a\" = add ]; then : > '{}'; sleep 60; fi\ndone\nexec '{}' \"$@\"\n",
                mark.display(),
                real_git.display()
            ),
        );
        let path = std::env::join_paths(
            std::iter::once(bin.path().to_path_buf())
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let before = tree_state(&repo);
        let head = git_out(&repo, &["rev-parse", "HEAD"]);
        let mut guarded = anodizer_command(&proj, &tag_args(mode, name), Some(&path));
        let child = guarded
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !mark.exists() {
            assert!(
                started.elapsed() < Duration::from_secs(120),
                "{mode}: git add never ran"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        let status = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
        let out = child.wait_with_output().unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!out.status.success(), "{mode}: {text}");
        assert!(
            started.elapsed() < Duration::from_secs(50),
            "{mode}: the run ended at the signal"
        );
        assert_eq!(tree_state(&repo), before, "{mode}: {text}");
        assert_eq!(git_out(&repo, &["rev-parse", "HEAD"]), head, "{mode}");
        assert!(
            text.contains("the run put back each file it wrote"),
            "{mode}: {text}"
        );
    }
}
