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
    let (code, out) = anodizer_status(cwd, args, path);
    (code == Some(0), out)
}

/// The exit code and the output of a run.
fn anodizer_status(
    cwd: &Path,
    args: &[String],
    path: Option<&std::ffi::OsStr>,
) -> (Option<i32>, String) {
    let out = anodizer_command(cwd, args, path).output().unwrap();
    (
        out.status.code(),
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

/// An enrolled version file git does not track holds the operator's draft,
/// so `tag` refuses it as untracked before any write, as it refuses the
/// same file after `git add`; once committed it rides in the bump commit.
/// An untracked `Cargo.lock` is no edit: it is refreshed and left out of
/// the commit.
#[test]
fn an_untracked_version_file_is_refused_and_an_untracked_lockfile_stays_out_of_the_bump_commit_in_every_config_mode()
 {
    assert!(
        tool_on_path("git") && tool_on_path("cargo"),
        "this test runs git and cargo"
    );
    for mode in MODES {
        let (_top, repo, proj, name) = fixture(mode, Lock::Untracked, "");
        enroll(&repo, &proj, "version_files:\n  - docs/install.md\n");
        write(&proj.join("docs/install.md"), "install 1.0.0\n");
        let head = git_out(&repo, &["rev-parse", "HEAD"]);
        let before = tree_state(&repo);
        let (code, out) = anodizer_status(&proj, &tag_args(mode, name), None);
        assert_eq!(code, Some(2), "{mode}: {out}");
        let refusal = "Error the version writeback would write over uncommitted changes, so nothing was written: docs/install.md (untracked); commit or stash them, then run again";
        assert!(
            out.lines().any(|l| l.trim_start() == refusal),
            "{mode}: {out}"
        );
        assert_eq!(tree_state(&repo), before, "{mode}: {out}");
        assert_eq!(git_out(&repo, &["rev-parse", "HEAD"]), head, "{mode}");

        run_git(&repo, &["add", "--", "docs/install.md"]);
        run_git(&repo, &["commit", "-q", "-m", "docs: install"]);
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

/// A version file named `:v.md` beside a `.gitignore` that names `v.md` is
/// read by git as the file it is, never as pathspec magic naming the
/// ignored `v.md`: untracked it is refused as untracked, and committed it is
/// rewritten and rides in the bump commit.
#[cfg(unix)]
#[test]
fn a_version_file_named_with_a_leading_colon_is_read_as_that_file_in_every_config_mode() {
    assert!(
        tool_on_path("git") && tool_on_path("cargo"),
        "this test runs git and cargo"
    );
    for mode in MODES {
        let (_top, repo, proj, name) = fixture(mode, Lock::Tracked, "");
        let ignore = repo.join(".gitignore");
        let text = std::fs::read_to_string(&ignore).unwrap();
        write(&ignore, &format!("{text}v.md\n"));
        run_git(&repo, &["commit", "-q", "-a", "-m", "chore: ignore v.md"]);
        enroll(&repo, &proj, "version_files:\n  - \":v.md\"\n");
        write(&proj.join(":v.md"), "v 1.0.0\n");
        let before = tree_state(&repo);
        let (code, out) = anodizer_status(&proj, &tag_args(mode, name), None);
        assert_eq!(code, Some(2), "{mode}: {out}");
        assert!(out.contains(":v.md (untracked)"), "{mode}: {out}");
        assert!(!out.contains("ignores"), "{mode}: {out}");
        assert_eq!(tree_state(&repo), before, "{mode}: {out}");

        let rel = proj
            .join(":v.md")
            .strip_prefix(&repo)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        run_git(&repo, &["add", "--", &format!(":(literal){rel}")]);
        run_git(&repo, &["commit", "-q", "-m", "docs: v"]);
        let (ok, out) = anodizer(&proj, &tag_args(mode, name), None);
        assert!(ok, "{mode}: {out}");
        assert!(!out.contains("ignores"), "{mode}: {out}");
        let committed = git_out(&repo, &["show", "--name-only", "--pretty=format:", "HEAD"]);
        assert!(committed.lines().any(|l| l == rel), "{mode}: {committed}");
        assert_eq!(
            std::fs::read_to_string(proj.join(":v.md")).unwrap(),
            "v 1.1.0\n",
            "{mode}"
        );
        assert_eq!(git_out(&repo, &["status", "--porcelain"]), "", "{mode}");
    }
}

/// A version file the operator renamed into place (`git mv`) is refused
/// naming it as renamed.
#[test]
fn a_renamed_version_file_is_refused_as_renamed_in_every_config_mode() {
    assert!(
        tool_on_path("git") && tool_on_path("cargo"),
        "this test runs git and cargo"
    );
    for mode in MODES {
        let (_top, repo, proj, name) = fixture(mode, Lock::Tracked, "");
        write(&proj.join("docs/old.md"), "install 1.0.0\n");
        run_git(&repo, &["add", "-A"]);
        run_git(&repo, &["commit", "-q", "-m", "docs: old"]);
        enroll(&repo, &proj, "version_files:\n  - docs/install.md\n");
        let rel = |f: &str| {
            proj.join(f)
                .strip_prefix(&repo)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        };
        run_git(&repo, &["mv", &rel("docs/old.md"), &rel("docs/install.md")]);
        let before = tree_state(&repo);
        let (code, out) = anodizer_status(&proj, &tag_args(mode, name), None);
        assert_eq!(code, Some(2), "{mode}: {out}");
        let refusal = "Error the version writeback would write over uncommitted changes, so nothing was written: docs/install.md (renamed); commit or stash them, then run again";
        assert!(
            out.lines().any(|l| l.trim_start() == refusal),
            "{mode}: {out}"
        );
        assert_eq!(tree_state(&repo), before, "{mode}: {out}");
    }
}

/// The repository's config holds no identity and `user.useConfigOnly`
/// keeps git from guessing one; the global and system configs are not read.
fn without_identity(repo: &Path) -> TempDir {
    run_git(repo, &["config", "--unset", "user.name"]);
    run_git(repo, &["config", "--unset", "user.email"]);
    run_git(repo, &["config", "user.useConfigOnly", "true"]);
    let home = TempDir::new().unwrap();
    write(&home.path().join(".gitconfig"), "");
    home
}

fn anodizer_without_identity(home: &Path, cwd: &Path, args: &[String]) -> (Option<i32>, String) {
    let mut cmd = anodizer_command(cwd, args, None);
    cmd.env("HOME", home)
        .env("GIT_CONFIG_GLOBAL", home.join(".gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1");
    for var in [
        "GIT_AUTHOR_NAME",
        "GIT_AUTHOR_EMAIL",
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
        "EMAIL",
    ] {
        cmd.env_remove(var);
    }
    let out = cmd.output().unwrap();
    (
        out.status.code(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

/// With no git identity the bump commit cannot be made, so `tag` and `bump
/// --commit` refuse before writing anything, and their dry runs warn with
/// the same text.
#[test]
fn a_run_without_a_git_identity_is_refused_before_any_write_in_every_config_mode() {
    assert!(
        tool_on_path("git") && tool_on_path("cargo"),
        "this test runs git and cargo"
    );
    const STOP: &str = "git has no committer identity, so the bump commit cannot be made: ";
    let page = anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/auto-tagging.md")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for mode in MODES {
        for command in ["tag", "bump"] {
            let case = format!("{mode} {command}");
            let (_top, repo, proj, name) = fixture(mode, Lock::Tracked, "");
            let home = without_identity(&repo);
            let args = if command == "tag" {
                tag_args(mode, name)
            } else {
                bump_args(mode, name)
            };
            let before = tree_state(&repo);
            let head = git_out(&repo, &["rev-parse", "HEAD"]);
            let mut dry = args.clone();
            dry.push("--dry-run".to_string());
            let (code, out) = anodizer_without_identity(home.path(), &proj, &dry);
            assert_eq!(code, Some(0), "{case}: {out}");
            let warned: Vec<&str> = out
                .lines()
                .map(str::trim_start)
                .filter(|l| l.starts_with("Warning would stop: "))
                .collect();
            assert_eq!(warned.len(), 2, "{case}: {out}");
            let stop = warned[0].strip_prefix("Warning would stop: ").unwrap();
            assert!(stop.starts_with(STOP), "{case}: {out}");
            assert!(
                page.contains(&format!(
                    "`{STOP}…; set user.name and user.email, then run again`"
                )),
                "advanced/auto-tagging.md quotes the identity refusal"
            );
            assert!(
                stop.ends_with("; set user.name and user.email, then run again"),
                "{case}: {out}"
            );
            assert_eq!(tree_state(&repo), before, "{case}: {out}");
            let (code, out) = anodizer_without_identity(home.path(), &proj, &args);
            assert_eq!(code, Some(2), "{case}: {out}");
            assert!(
                out.lines()
                    .map(str::trim_start)
                    .any(|l| l == format!("Error {stop}")),
                "{case}: {out}"
            );
            assert!(
                !out.contains("put back"),
                "{case}: nothing was written: {out}"
            );
            assert_eq!(tree_state(&repo), before, "{case}: {out}");
            assert_eq!(git_out(&repo, &["rev-parse", "HEAD"]), head, "{case}");
        }
    }
}

/// Every refusal `tag` and `bump --commit` make before writing anything
/// exits 2 and carries the deterministic class marker; a lock refresh
/// cargo refuses, which comes after the writeback wrote, exits 1. The
/// auto-tagging page states both.
#[test]
fn every_pre_write_refusal_of_tag_and_bump_exits_2_in_every_config_mode() {
    assert!(
        tool_on_path("git") && tool_on_path("cargo"),
        "this test runs git and cargo"
    );
    let page = anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/auto-tagging.md")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for sentence in [
        "Every refusal made before the writeback writes anything (an uncommitted edit in a file it writes, a dirty tree for `bump`, a missing git identity, an enrolled version file that is missing or whose `match` selects nothing) exits `2` with the `anodizer-error-class: deterministic` line",
        "A dry run stops on a missing version file or a `match` that selects nothing with the same error, since its preview reads the same file.",
        "`anodizer bump --commit --dry-run` stops the same way on a refusal its writeback meets (a root `Cargo.toml` with no `[workspace.package]` table, say) instead of warning and going on.",
        "A `cargo update` that fails after the writeback wrote exits `1`, with the files put back.",
        "Every exit code is listed under [Exit codes](@/docs/reference/cli.md#exit-codes).",
    ] {
        assert!(
            page.contains(sentence),
            "advanced/auto-tagging.md: {sentence}"
        );
    }
    for mode in MODES {
        let edited = |command: &str, allow_dirty: bool| {
            let (top, repo, proj, name) = fixture(mode, Lock::Tracked, "");
            edit_manifest_staged_and_unstaged(&repo, &proj, mode);
            let mut args = if command == "tag" {
                tag_args(mode, name)
            } else {
                bump_args(mode, name)
            };
            if allow_dirty {
                args.push("--allow-dirty".to_string());
            }
            let (code, out) = anodizer_status(&proj, &args, None);
            drop(top);
            (code, out)
        };
        // Each stops in the plan pass, before the writeback's first write:
        // no `updated` line, the tree, HEAD and the tags as they were, a dry
        // run stopped by the same error.
        let plan_refusal = |anchor: bool, dry_run: bool| {
            let (top, repo, proj, name) = fixture(mode, Lock::Tracked, "");
            if anchor {
                write(&proj.join("docs/install.md"), "install 1.0.0\n");
                run_git(&repo, &["add", "-A"]);
                enroll(
                    &repo,
                    &proj,
                    "version_files:\n  - path: docs/install.md\n    match: \"nomatch {version}\"\n",
                );
            } else {
                enroll(&repo, &proj, "version_files:\n  - docs/missing.md\n");
            }
            let head = git_out(&repo, &["rev-parse", "HEAD"]);
            let tags = git_out(&repo, &["tag", "--list"]);
            let before = tree_state(&repo);
            let mut args = tag_args(mode, name);
            if dry_run {
                args.push("--dry-run".to_string());
            }
            let (code, out) = anodizer_status(&proj, &args, None);
            let want = if anchor {
                "with match \"nomatch {version}\" but it matched nothing"
            } else {
                "failed to read version file docs/missing.md"
            };
            let case = format!("{mode} anchor={anchor} dry_run={dry_run}");
            assert!(out.contains(want), "{case}: {out}");
            assert!(
                !out.contains("updated ") && !out.contains("would stop"),
                "{case}: {out}"
            );
            assert_eq!(git_out(&repo, &["rev-parse", "HEAD"]), head, "{case}");
            assert_eq!(git_out(&repo, &["tag", "--list"]), tags, "{case}");
            assert_eq!(tree_state(&repo), before, "{case}");
            drop(top);
            (code, out)
        };
        for (case, (code, out)) in [
            ("tag over an edit", edited("tag", false)),
            ("bump over a dirty tree", edited("bump", false)),
            ("bump --allow-dirty over an edit", edited("bump", true)),
            (
                "tag with a missing version file",
                plan_refusal(false, false),
            ),
            (
                "tag --dry-run with a missing version file",
                plan_refusal(false, true),
            ),
            (
                "tag with an anchor that matches nothing",
                plan_refusal(true, false),
            ),
            (
                "tag --dry-run with an anchor that matches nothing",
                plan_refusal(true, true),
            ),
        ] {
            assert_eq!(code, Some(2), "{mode} {case}: {out}");
            assert!(
                out.contains(anodizer_core::error_class::CLASS_MARKER),
                "{mode} {case}: {out}"
            );
        }
        let (_top, _repo, proj, name) = fixture(mode, Lock::Tracked, "");
        for dry_run in [false, true] {
            let mut args: Vec<String> = ["tag", "--crate", "nosuch"].map(String::from).to_vec();
            if dry_run {
                args.push("--dry-run".to_string());
            }
            let (code, out) = anodizer_status(&proj, &args, None);
            let case = format!("{mode} tag --crate nosuch dry_run={dry_run}");
            assert_eq!(code, Some(2), "{case}: {out}");
            assert!(
                out.contains(anodizer_core::error_class::CLASS_MARKER),
                "{case}: {out}"
            );
            assert!(
                out.contains("--crate nosuch: no such crate in the configuration (known crates: ")
                    && out.contains(name),
                "{case}: {out}"
            );
        }
        let (_tools, path) = refusing_cargo();
        let (code, out) = anodizer_status(&proj, &tag_args(mode, name), Some(&path));
        assert_eq!(code, Some(1), "{mode} refused lock refresh: {out}");
    }
}

/// A single crate with `version_sync` off makes no bump commit, so `tag`
/// leaves its enrolled version file and its changelog as they are and says
/// so, naming them and the setting that rewrites them, in the dry run and the
/// real run. A lockstep repository, and per-crate tags and `workspaces:`
/// whether the run is a bare `tag` or `tag --crate`, rewrite the file
/// whatever `version_sync` says, and print no such warning.
#[test]
fn a_single_crate_without_version_sync_says_it_leaves_its_version_files_in_every_config_mode() {
    assert!(
        tool_on_path("git") && tool_on_path("cargo"),
        "this test runs git and cargo"
    );
    // (mode, `--crate` given, the crate the warning names when it is printed)
    let cases: [(&str, bool, Option<&str>); 6] = [
        ("single crate", false, Some("n")),
        ("lockstep", false, None),
        ("per-crate", true, None),
        ("per-crate", false, None),
        ("workspaces", true, None),
        ("workspaces", false, None),
    ];
    for (mode, by_crate, warned) in cases {
        let base = if mode == "workspaces" {
            "per-crate"
        } else {
            mode
        };
        let (_top, repo, proj, name) = fixture(base, Lock::Tracked, "");
        let label = format!("{mode} (--crate: {by_crate})");
        let config = proj.join(".anodizer.yaml");
        let text = if mode == "workspaces" {
            "workspaces:\n  - name: wa\n    crates:\n      - name: a\n        path: a\n        tag_template: \"a-v{{ .Version }}\"\n  - name: wb\n    crates:\n      - name: b\n        path: b\n        tag_template: \"b-v{{ .Version }}\"\n".to_string()
        } else {
            std::fs::read_to_string(&config)
                .unwrap()
                .replace("    version_sync:\n      enabled: true\n", "")
        };
        write(&config, &text);
        write(&proj.join("docs/install.md"), "install 1.0.0\n");
        write(&proj.join("CHANGELOG.md"), "# Changelog\n");
        run_git(&repo, &["add", "-A"]);
        enroll(
            &repo,
            &proj,
            "version_files:\n  - docs/install.md\nchangelog: {}\n",
        );
        let mut args = if by_crate {
            tag_args(base, name)
        } else {
            vec!["tag".to_string()]
        };
        args.push("--changelog".to_string());
        let mut dry = args.clone();
        dry.push("--dry-run".to_string());
        let (ok, dry_out) = anodizer(&proj, &dry, None);
        assert!(ok, "{label}: {dry_out}");
        let (ok, out) = anodizer(&proj, &args, None);
        assert!(ok, "{label}: {out}");
        let install = std::fs::read_to_string(proj.join("docs/install.md")).unwrap();
        if let Some(owner) = warned {
            let warning = format!(
                "Warning version_sync is off for '{owner}', so the tag leaves docs/install.md and the changelog as they are and makes no bump commit; set version_sync.enabled: true on the crate to rewrite them in the bump commit"
            );
            for text in [&dry_out, &out] {
                assert!(
                    text.lines().any(|l| l.trim_start() == warning),
                    "{label}: {text}"
                );
            }
            let page =
                anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/auto-tagging.md")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
            let quoted = warning
                .trim_start_matches("Warning ")
                .replace(&format!("'{owner}'"), "'app'");
            assert!(
                page.contains(&format!("`{quoted}`")),
                "{label}: the page quotes {quoted}"
            );
            assert_eq!(install, "install 1.0.0\n", "{label}");
            assert_eq!(
                git_out(&repo, &["tag", "--points-at", "HEAD"]),
                "v1.1.0",
                "{label}"
            );
        } else {
            for text in [&dry_out, &out] {
                assert!(!text.contains("version_sync is off"), "{label}: {text}");
            }
            assert_eq!(install, "install 1.1.0\n", "{label}: {out}");
        }
    }
    for page in ["advanced/auto-tagging.md", "advanced/monorepo.md"] {
        let text = anodizer_core::test_helpers::docs_pages::read_docs_page(page)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(text.contains(VERSION_SYNC_RULE), "{page} states the rule");
    }
}

/// The rule the cases above hold, stated the same on the auto-tagging and
/// monorepo pages.
const VERSION_SYNC_RULE: &str = "`version_sync` decides whether a bump commit is made only for a single crate. A lockstep workspace, and a repository whose crates tag separately (per-crate tags or `workspaces:`), make the bump commit whatever `version_sync` says, a bare `tag` and `tag --crate <name>` alike.";

/// The manifest each config mode's writeback rewrites, as the refusal names
/// it from the project directory.
fn rewritten_manifest(mode: &str) -> &'static str {
    match mode {
        "per-crate" => "b/Cargo.toml",
        _ => "Cargo.toml",
    }
}

/// Appends `line` to the manifest the writeback rewrites, staged, then
/// another line left unstaged.
fn edit_manifest_staged_and_unstaged(repo: &Path, proj: &Path, mode: &str) {
    let manifest = proj.join(rewritten_manifest(mode));
    let text = std::fs::read_to_string(&manifest).unwrap();
    write(&manifest, &format!("{text}# staged by the operator\n"));
    run_git(repo, &["add", "-A"]);
    write(
        &manifest,
        &format!("{text}# staged by the operator\n# and an unstaged line\n"),
    );
}

/// `tag` and `bump --commit` refuse a writeback over the operator's
/// uncommitted edits before writing anything: no `cargo update`, no
/// put-back. The refusal names each file with its state, and on `bump`
/// says `--allow-dirty` does not cover it.
#[test]
fn a_writeback_over_uncommitted_edits_is_refused_before_any_write_in_every_config_mode() {
    assert!(
        tool_on_path("git") && tool_on_path("cargo"),
        "this test runs git and cargo"
    );
    for mode in MODES {
        for command in ["tag", "bump"] {
            let (_top, repo, proj, name) = fixture(mode, Lock::Tracked, "");
            enroll(&repo, &proj, "version_files:\n  - docs/install.md\n");
            write(&proj.join("docs/install.md"), "install 1.0.0\n");
            run_git(&repo, &["add", "-A"]);
            run_git(&repo, &["commit", "-q", "-m", "chore: install doc"]);
            edit_manifest_staged_and_unstaged(&repo, &proj, mode);
            write(
                &proj.join("docs/install.md"),
                "install 1.0.0\nan unstaged note\n",
            );
            let head = git_out(&repo, &["rev-parse", "HEAD"]);
            let tags = git_out(&repo, &["tag", "--list"]);
            let before = tree_state(&repo);
            // A cargo that refuses every call: the refusal comes before any
            // `cargo update`, so the run never reaches it.
            let (_tools, path) = refusing_cargo();
            let args = if command == "tag" {
                tag_args(mode, name)
            } else {
                let mut a = bump_args(mode, name);
                a.push("--allow-dirty".to_string());
                a
            };
            let (ok, out) = anodizer(&proj, &args, Some(&path));
            assert!(!ok, "{mode} {command}: {out}");
            assert!(
                out.contains(
                    "the version writeback would write over uncommitted changes, so nothing was written: "
                ),
                "{mode} {command}: {out}"
            );
            let manifest = format!("{} (staged and unstaged)", rewritten_manifest(mode));
            assert!(out.contains(&manifest), "{mode} {command}: {out}");
            assert!(
                out.contains("; commit or stash them, then run again"),
                "{mode} {command}: {out}"
            );
            if command == "tag" {
                assert!(
                    out.contains("docs/install.md (unstaged)"),
                    "{mode} {command}: {out}"
                );
                assert!(!out.contains("--allow-dirty"), "{mode} {command}: {out}");
            } else {
                assert!(
                    out.contains("(`--allow-dirty` does not cover a file the writeback writes)"),
                    "{mode} {command}: {out}"
                );
            }
            assert!(!out.contains("put back"), "{mode} {command}: {out}");
            assert!(
                !out.contains("the lock refresh was refused"),
                "{mode} {command}: {out}"
            );
            assert_eq!(tree_state(&repo), before, "{mode} {command}: {out}");
            assert_eq!(git_out(&repo, &["rev-parse", "HEAD"]), head, "{mode}");
            assert_eq!(git_out(&repo, &["tag", "--list"]), tags, "{mode}");
        }
    }
}

/// A version file a merge left in conflict is an edit whatever its index
/// code, so `tag` refuses it naming the conflict.
#[test]
fn a_version_file_left_unmerged_is_refused_naming_the_conflict_in_every_config_mode() {
    assert!(
        tool_on_path("git") && tool_on_path("cargo"),
        "this test runs git and cargo"
    );
    for mode in MODES {
        let (_top, repo, proj, name) = fixture(mode, Lock::Tracked, "");
        enroll(&repo, &proj, "version_files:\n  - docs/install.md\n");
        let doc = proj.join("docs/install.md");
        write(&doc, "install 1.0.0\nnotes\n");
        run_git(&repo, &["add", "-A"]);
        run_git(&repo, &["commit", "-q", "-m", "chore: install doc"]);
        run_git(&repo, &["branch", "side"]);
        write(&doc, "install 1.0.0\nnotes on master\n");
        run_git(&repo, &["commit", "-q", "-a", "-m", "chore: master notes"]);
        run_git(&repo, &["switch", "-q", "side"]);
        write(&doc, "install 1.0.0\nnotes on side\n");
        run_git(&repo, &["commit", "-q", "-a", "-m", "chore: side notes"]);
        run_git(&repo, &["switch", "-q", "master"]);
        let merge = git_out(&repo, &["merge", "side"]);
        assert!(
            git_out(&repo, &["status", "--porcelain"]).contains("UU docs/install.md"),
            "{mode}: {merge}"
        );
        let head = git_out(&repo, &["rev-parse", "HEAD"]);
        let before = tree_state(&repo);
        let (ok, out) = anodizer(&proj, &tag_args(mode, name), None);
        assert!(!ok, "{mode}: {out}");
        assert!(
            out.contains("docs/install.md (unmerged: a merge conflict)"),
            "{mode}: {out}"
        );
        assert_eq!(tree_state(&repo), before, "{mode}: {out}");
        assert_eq!(git_out(&repo, &["rev-parse", "HEAD"]), head, "{mode}");
    }
}

/// A dry run warns `would stop:` with the refusal the real run stops on,
/// the first one the real run meets, and repeats it as the command ends;
/// it writes nothing. `bump` refuses a dirty tree before the writeback is
/// read, so without `--allow-dirty` that is the stop, whether the edited
/// file is one the bump writes or another; with it, the writeback's
/// refusal is. `tag` has no dirty-tree check: an edit in a file it writes
/// is its stop, and an edit in another file is none.
#[test]
fn a_dry_run_over_uncommitted_edits_warns_and_repeats_the_refusal_in_every_config_mode() {
    assert!(
        tool_on_path("git") && tool_on_path("cargo"),
        "this test runs git and cargo"
    );
    const DIRTY: &str = "working tree has uncommitted changes — commit them or pass --allow-dirty";
    for mode in MODES {
        let writeback = format!(
            "the version writeback would write over uncommitted changes, so nothing was written: {} (staged and unstaged); commit or stash them, then run again",
            rewritten_manifest(mode)
        );
        let cases: [(&str, bool, Option<String>); 6] = [
            ("tag", true, Some(writeback.clone())),
            ("bump", true, Some(DIRTY.to_string())),
            (
                "bump --allow-dirty",
                true,
                Some(format!(
                    "{writeback} (`--allow-dirty` does not cover a file the writeback writes)"
                )),
            ),
            ("tag", false, None),
            ("bump", false, Some(DIRTY.to_string())),
            ("bump --allow-dirty", false, None),
        ];
        for (command, manifest_edited, stop) in cases {
            let (_top, repo, proj, name) = fixture(mode, Lock::Tracked, "");
            if manifest_edited {
                edit_manifest_staged_and_unstaged(&repo, &proj, mode);
            } else {
                write(&repo.join("notes.txt"), "an unrelated edit\n");
            }
            let head = git_out(&repo, &["rev-parse", "HEAD"]);
            let before = tree_state(&repo);
            let mut args = if command == "tag" {
                tag_args(mode, name)
            } else {
                bump_args(mode, name)
            };
            if command.ends_with("--allow-dirty") {
                args.push("--allow-dirty".to_string());
            }
            let case = format!("{mode} {command} (manifest edited: {manifest_edited})");
            let mut dry = args.clone();
            dry.push("--dry-run".to_string());
            let (ok, out) = anodizer(&proj, &dry, None);
            assert!(ok, "{case}: {out}");
            let warned: Vec<&str> = out
                .lines()
                .map(str::trim_start)
                .filter(|l| l.starts_with("Warning would stop: "))
                .collect();
            assert_eq!(tree_state(&repo), before, "{case}: {out}");
            assert_eq!(git_out(&repo, &["rev-parse", "HEAD"]), head, "{case}");
            let Some(stop) = stop else {
                assert!(warned.is_empty(), "{case}: {out}");
                continue;
            };
            let expected = format!("Warning would stop: {stop}");
            assert_eq!(
                warned,
                [expected.as_str(), expected.as_str()],
                "{case}: {out}"
            );
            let last = out
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap()
                .trim_start();
            assert_eq!(last, expected, "{case}: the warning ends the run: {out}");
            // The real run stops on the same text, before any write.
            let (ok, out) = anodizer(&proj, &args, None);
            assert!(!ok, "{case}: {out}");
            assert!(
                out.lines()
                    .map(str::trim_start)
                    .any(|l| l == format!("Error {stop}")),
                "{case}: {out}"
            );
            assert_eq!(tree_state(&repo), before, "{case}: {out}");
            assert_eq!(git_out(&repo, &["rev-parse", "HEAD"]), head, "{case}");
        }
    }
}

/// `bump` without `--commit` makes no commit: it rewrites the manifests,
/// refreshes the lockfile and leaves both modified for the operator.
#[test]
fn bump_without_commit_leaves_the_manifests_and_the_refreshed_lockfile_modified_in_every_config_mode()
 {
    assert!(
        tool_on_path("git") && tool_on_path("cargo"),
        "this test runs git and cargo"
    );
    for mode in MODES {
        let (_top, repo, proj, name) = fixture(mode, Lock::Tracked, "");
        let head = git_out(&repo, &["rev-parse", "HEAD"]);
        let args: Vec<String> = bump_args(mode, name)
            .into_iter()
            .filter(|a| a != "--commit")
            .collect();
        let (ok, out) = anodizer(&proj, &args, None);
        assert!(ok, "{mode}: {out}");
        assert_eq!(git_out(&repo, &["rev-parse", "HEAD"]), head, "{mode}");
        let status = git_out(&repo, &["status", "--porcelain"]);
        let modified: Vec<&str> = status.lines().map(str::trim).collect();
        assert!(modified.contains(&"M Cargo.lock"), "{mode}: {status}");
        assert!(
            modified.contains(&format!("M {}", rewritten_manifest(mode)).as_str()),
            "{mode}: {status}"
        );
        let lock = std::fs::read_to_string(proj.join("Cargo.lock")).unwrap();
        assert!(lock.contains("version = \"1.0.1\""), "{mode}: {lock}");
    }
}

/// A crate whose directory is named like a glob (`crates/[a]`) beside the
/// directory the glob matches (`crates/a`) reads only its own commits: a
/// change to the sibling alone gives it nothing to release.
#[test]
fn a_crate_directory_named_like_a_glob_counts_only_its_own_commits() {
    assert!(
        tool_on_path("git") && tool_on_path("cargo"),
        "this test runs git and cargo"
    );
    let top = TempDir::new().unwrap();
    let repo = top.path().join("repo");
    write(
        &repo.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n",
    );
    package(&repo.join("crates/[a]"), "a", "version = \"1.0.0\"");
    package(&repo.join("crates/a"), "b", "version = \"1.0.0\"");
    write(
        &repo.join(".anodizer.yaml"),
        "crates:\n  - name: a\n    path: \"crates/[a]\"\n    tag_template: \"a-v{{ .Version }}\"\n  - name: b\n    path: crates/a\n    tag_template: \"b-v{{ .Version }}\"\n",
    );
    write(&repo.join(".gitignore"), "dist/\ntarget/\n");
    run_git(&repo, &["init", "-q", "-b", "master"]);
    run_git(&repo, &["config", "user.name", "Test"]);
    run_git(&repo, &["config", "user.email", "test@example.com"]);
    run_git(&repo, &["add", "-A"]);
    run_git(&repo, &["commit", "-q", "-m", "feat: first"]);
    run_git(&repo, &["tag", "a-v1.0.0"]);
    run_git(&repo, &["tag", "b-v1.0.0"]);
    write(
        &repo.join("crates/a/src/main.rs"),
        "fn main() { println!(\"sibling\"); }\n",
    );
    run_git(
        &repo,
        &["commit", "-q", "-a", "-m", "feat: the sibling only"],
    );
    let run = |name: &str| {
        let args: Vec<String> = ["tag", "--crate", name, "--dry-run"]
            .map(String::from)
            .to_vec();
        let (ok, out) = anodizer(&repo, &args, None);
        assert!(ok, "{name}: {out}");
        out
    };
    let own = run("a");
    assert!(own.contains("part=none"), "the glob-named crate: {own}");
    let sibling = run("b");
    assert!(
        sibling.contains("new_tag=b-v1.1.0"),
        "the sibling: {sibling}"
    );
}

/// The refusals and the dry-run warnings quoted on the auto-tagging page
/// are what `tag`, `bump --commit --dry-run` and `bump --commit
/// --allow-dirty` print over an edited manifest, and the files the page
/// says each command writes are the ones it commits.
#[test]
fn the_writeback_refusals_quoted_in_the_auto_tagging_docs_are_what_tag_and_bump_print() {
    assert!(
        tool_on_path("git") && tool_on_path("cargo"),
        "this test runs git and cargo"
    );
    let page = anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/auto-tagging.md");
    let quoted = |label: &str| -> Vec<String> {
        page.lines()
            .filter_map(|l| l.trim_start().strip_prefix(label))
            .map(String::from)
            .collect()
    };
    let printed = |out: &str, label: &str| -> Vec<String> {
        out.lines()
            .filter_map(|l| l.trim_start().strip_prefix(label))
            .map(String::from)
            .collect()
    };
    let (_top, repo, proj, name) = fixture("single crate", Lock::Tracked, "");
    let manifest = proj.join("Cargo.toml");
    let text = std::fs::read_to_string(&manifest).unwrap();
    write(&manifest, &format!("{text}# an operator edit\n"));
    let (ok, tag) = anodizer(&proj, &tag_args("single crate", name), None);
    assert!(!ok, "{tag}");
    let mut dry_args = tag_args("single crate", name);
    dry_args.push("--dry-run".to_string());
    let (ok, dry) = anodizer(&proj, &dry_args, None);
    assert!(ok, "{dry}");
    let mut bump_dry = bump_args("single crate", name);
    bump_dry.push("--dry-run".to_string());
    let (ok, bump_dry) = anodizer(&proj, &bump_dry, None);
    assert!(ok, "{bump_dry}");
    edit_manifest_staged_and_unstaged(&repo, &proj, "single crate");
    let mut bump = bump_args("single crate", name);
    bump.push("--allow-dirty".to_string());
    let (ok, bump) = anodizer(&proj, &bump, None);
    assert!(!ok, "{bump}");

    let mut errors = printed(&tag, "Error ");
    errors.extend(printed(&bump, "Error "));
    let mut warnings = printed(&dry, "Warning ");
    warnings.dedup();
    let mut bump_warnings = printed(&bump_dry, "Warning ");
    bump_warnings.dedup();
    warnings.extend(bump_warnings);
    // The `--changelog` warnings are held by
    // `the_changelog_flag_writes_the_changelog_or_says_why_not_in_every_config_mode`.
    let writeback_warnings: Vec<String> = quoted("Warning ")
        .into_iter()
        .filter(|l| !l.starts_with("--changelog "))
        .collect();
    assert_eq!(quoted("Error "), errors, "the page's Error lines");
    assert_eq!(writeback_warnings, warnings, "the page's Warning lines");
    assert_eq!(quoted("Error ").len(), 2, "the page quotes two Error lines");
    assert_eq!(
        quoted("Warning ").len(),
        4,
        "the page quotes four Warning lines"
    );

    // The page names the files each command writes: `tag` rewrites an
    // enrolled version file, `bump --commit` leaves it as it is.
    for sentence in [
        "`anodizer tag` writes the manifests, the `Cargo.lock`, the enrolled `version_files` and, with `--changelog`, the changelog.",
        "`anodizer bump --commit` writes the manifests, the `Cargo.lock` and, with `--changelog`, the changelog; it rewrites no `version_files`.",
    ] {
        assert!(page.lines().any(|l| l == sentence), "{sentence}");
    }
    for mode in MODES {
        for command in ["tag", "bump"] {
            let (_top, repo, proj, name) = fixture(mode, Lock::Tracked, "");
            enroll(&repo, &proj, "version_files:\n  - docs/install.md\n");
            write(&proj.join("docs/install.md"), "install 1.0.0\n");
            run_git(&repo, &["add", "-A"]);
            run_git(&repo, &["commit", "-q", "-m", "docs: install"]);
            let args = if command == "tag" {
                tag_args(mode, name)
            } else {
                bump_args(mode, name)
            };
            let (ok, out) = anodizer(&proj, &args, None);
            assert!(ok, "{mode} {command}: {out}");
            let committed = git_out(&repo, &["show", "--name-only", "--format=", "HEAD"]);
            let install = std::fs::read_to_string(proj.join("docs/install.md")).unwrap();
            if command == "tag" {
                assert!(
                    committed.lines().any(|l| l == "docs/install.md"),
                    "{mode}: {committed}"
                );
                assert_ne!(install, "install 1.0.0\n", "{mode} {command}");
            } else {
                assert!(
                    !committed.lines().any(|l| l == "docs/install.md"),
                    "{mode}: {committed}"
                );
                assert_eq!(install, "install 1.0.0\n", "{mode} {command}");
            }
        }
    }
}

/// A version file `HEAD` does not hold that the operator marked to add
/// (`git add -N`) or staged (`git add`) holds their own content, so `tag`
/// refuses it before any write, naming the state, in every config mode.
#[test]
fn an_intent_to_add_or_newly_staged_version_file_is_refused_in_every_config_mode() {
    assert!(
        tool_on_path("git") && tool_on_path("cargo"),
        "this test runs git and cargo"
    );
    for mode in MODES {
        for (flag, state) in [("-N", "intent-to-add"), ("--", "newly staged")] {
            let (_top, repo, proj, name) = fixture(mode, Lock::Tracked, "");
            enroll(&repo, &proj, "version_files:\n  - docs/new.md\n");
            write(&proj.join("docs/new.md"), "operator draft 1.0.0\n");
            let rel = proj
                .join("docs/new.md")
                .strip_prefix(&repo)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            run_git(&repo, &["add", flag, &rel]);
            let head = git_out(&repo, &["rev-parse", "HEAD"]);
            let before = tree_state(&repo);
            let (ok, out) = anodizer(&proj, &tag_args(mode, name), None);
            assert!(!ok, "{mode} {state}: {out}");
            let refusal = format!(
                "Error the version writeback would write over uncommitted changes, so nothing was written: docs/new.md ({state}); commit or stash them, then run again"
            );
            assert!(
                out.lines().any(|l| l.trim_start() == refusal),
                "{mode} {state}: {out}"
            );
            assert_eq!(tree_state(&repo), before, "{mode} {state}: {out}");
            assert_eq!(git_out(&repo, &["rev-parse", "HEAD"]), head, "{mode}");
        }
    }
}

/// A file the writeback wrote that changes during the run (here a `cargo`
/// on `PATH` that appends to the enrolled version file while it refreshes
/// the lockfile, and in one case stages it) stops the commit in every
/// config mode through the one check, named as changed during the run. The
/// put-back takes the run's rewrite out and keeps the change, staged when
/// it was staged, and the note names one outcome for the file. Single
/// crate and per-crate write the version file before the lock refresh, so
/// the run undoes its rewrite around the change; lockstep writes it after,
/// so the run puts back the bytes it found, change included.
#[cfg(unix)]
#[test]
fn a_file_changed_between_the_writeback_and_the_commit_is_refused_in_every_config_mode() {
    assert!(
        tool_on_path("git") && tool_on_path("cargo"),
        "this test runs git and cargo"
    );
    let real_cargo = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join("cargo"))
        .find(|p| p.is_file())
        .unwrap();
    for mode in MODES {
        for how in ["unstaged", "staged", "staged then edited", "staged only"] {
            let case = format!("{mode} ({how})");
            let (_top, repo, proj, name) = fixture(mode, Lock::Tracked, "");
            enroll(&repo, &proj, "version_files:\n  - docs/install.md\n");
            let install = proj.join("docs/install.md");
            write(&install, "install 1.0.0\n\nnotes\n");
            run_git(&repo, &["add", "-A"]);
            run_git(&repo, &["commit", "-q", "-m", "docs: install"]);
            let bin = TempDir::new().unwrap();
            let (r, f) = (repo.display(), install.display());
            let rel = install.strip_prefix(&repo).unwrap().display().to_string();
            // `staged only` stages the edit as `git add -p` does, the file
            // left alone.
            let race = match how {
                "unstaged" => format!("echo 'racing operator edit' >> '{f}'; "),
                "staged" => {
                    format!("echo 'racing operator edit' >> '{f}'; git -C '{r}' add -- '{f}'; ")
                }
                "staged then edited" => format!(
                    "echo 'racing operator edit' >> '{f}'; git -C '{r}' add -- '{f}'; echo 'more' >> '{f}'; "
                ),
                _ => format!(
                    "oid=$( (cat '{f}'; echo 'racing operator edit') | git -C '{r}' hash-object -w --stdin); git -C '{r}' update-index --cacheinfo \"100644,$oid,{rel}\"; "
                ),
            };
            anodizer_core::test_helpers::fake_tool::write_executable_script(
                &bin.path().join("cargo"),
                &format!(
                    "#!/bin/sh\nif [ \"$1\" = update ]; then {race}exit 0; fi\nexec '{}' \"$@\"\n",
                    real_cargo.display()
                ),
            );
            let path = std::env::join_paths(
                std::iter::once(bin.path().to_path_buf())
                    .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
            )
            .unwrap();
            let head = git_out(&repo, &["rev-parse", "HEAD"]);
            let tags = git_out(&repo, &["tag"]);
            let (ok, out) = anodizer(&proj, &tag_args(mode, name), Some(&path));
            assert!(!ok, "{case}: {out}");
            let refusal = "Error the bump commit would carry edits the run did not make: docs/install.md changed during the run; commit or stash them, then run again";
            assert!(
                out.lines().any(|l| l.trim_start() == refusal),
                "{case}: {out}"
            );
            assert_eq!(git_out(&repo, &["rev-parse", "HEAD"]), head, "{case}");
            assert_eq!(git_out(&repo, &["tag"]), tags, "{case}");
            let (file, staged, status) = match how {
                "unstaged" => (
                    "install 1.0.0\n\nnotes\nracing operator edit\n",
                    "install 1.0.0\n\nnotes",
                    "M docs/install.md",
                ),
                "staged" => (
                    "install 1.0.0\n\nnotes\nracing operator edit\n",
                    "install 1.0.0\n\nnotes\nracing operator edit",
                    "M  docs/install.md",
                ),
                "staged then edited" => (
                    "install 1.0.0\n\nnotes\nracing operator edit\nmore\n",
                    "install 1.0.0\n\nnotes\nracing operator edit",
                    "MM docs/install.md",
                ),
                _ => (
                    "install 1.0.0\n\nnotes\n",
                    "install 1.0.0\n\nnotes\nracing operator edit",
                    "MM docs/install.md",
                ),
            };
            assert_eq!(
                std::fs::read_to_string(&install).unwrap(),
                file,
                "{case}: the run's rewrite is undone and the change kept: {out}"
            );
            assert_eq!(
                git_out(&repo, &["show", &format!(":{rel}")]),
                staged,
                "{case}: the staged copy keeps the operator's staging without the run's rewrite: {out}"
            );
            assert_eq!(
                git_out(&repo, &["status", "--porcelain"]),
                status,
                "{case}: only the changed file is left modified, staged as it was: {out}"
            );
            for diff in [&["diff", "--cached"][..], &["diff"][..]] {
                let text = git_out(&repo, diff);
                assert!(
                    !text.contains("1.0.1"),
                    "{case}: {diff:?} holds the bump: {text}"
                );
            }
            assert!(!out.contains("could not put back"), "{case}: {out}");
            let notes: Vec<&str> = out
                .lines()
                .filter(|l| l.contains("the run put back") || l.contains("the run undid"))
                .collect();
            assert_eq!(notes.len(), 1, "{case}: one note line: {out}");
            let named = notes[0].matches("docs/install.md").count();
            assert_eq!(named, 1, "{case}: the note names the file once: {out}");
            if mode == "single crate" && how == "unstaged" {
                let page = anodizer_core::test_helpers::docs_pages::read_docs_page(
                    "advanced/auto-tagging.md",
                );
                let note = notes[0].trim_start().trim_start_matches("caused by: ");
                assert!(
                    page.lines().any(|l| l == note),
                    "advanced/auto-tagging.md quotes the put-back note as printed: {note}"
                );
            }
            // Lockstep and the per-crate path (`tag --crate`) write the version
            // file after the lock refresh, so the refresh's change came first
            // and the whole file is put back.
            if mode != "single crate" {
                assert!(
                    notes[0].contains("the run put back each file it wrote as it found it: "),
                    "{case}: {out}"
                );
            } else if how != "staged only" {
                assert!(
                    notes[0].contains(
                        "undid its rewrite of docs/install.md and kept the change made after it"
                    ),
                    "{case}: {out}"
                );
            }
        }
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
