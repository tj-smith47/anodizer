use super::*;
use crate::test_helpers::spawn::{git_test_ok, git_test_stdout};
use serial_test::serial;

/// A repository with `a.txt` and `b.txt` committed.
fn repo() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    git_test_ok(dir, &["init", "-q", "-b", "master"]);
    git_test_ok(dir, &["config", "user.email", "ada@x.com"]);
    git_test_ok(dir, &["config", "user.name", "Ada"]);
    std::fs::write(dir.join("a.txt"), "a0\n").unwrap();
    std::fs::write(dir.join("b.txt"), "b0\n").unwrap();
    git_test_ok(dir, &["add", "."]);
    git_test_ok(dir, &["commit", "-q", "-m", "initial"]);
    tmp
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[test]
#[serial(tree_guard)]
fn a_failed_writeback_puts_back_only_what_it_wrote() {
    let tmp = repo();
    let dir = tmp.path();
    let err = TreeGuard::take(dir)
        .on_error(|| -> anyhow::Result<()> {
            write_recorded(&dir.join("a.txt"), "a1\n")?;
            write_recorded(&dir.join("new.txt"), "n\n")?;
            // an edit the writeback did not make, while it ran
            std::fs::write(dir.join("b.txt"), "operator edit\n")?;
            anyhow::bail!("cargo update failed")
        })
        .unwrap_err();
    assert_eq!(read(&dir.join("a.txt")), "a0\n");
    assert!(
        !dir.join("new.txt").exists(),
        "a file the run created is removed"
    );
    assert_eq!(read(&dir.join("b.txt")), "operator edit\n");
    let chain: Vec<String> = err.chain().map(ToString::to_string).collect();
    assert_eq!(
        chain[0], "cargo update failed",
        "the failure is the headline"
    );
    assert!(
        chain[1].starts_with("the run put back each file it wrote"),
        "{chain:?}"
    );
    assert!(
        chain[1].contains("a.txt") && chain[1].contains("new.txt"),
        "{chain:?}"
    );
    assert!(!chain[1].contains("b.txt"), "{chain:?}");
}

#[test]
#[serial(tree_guard)]
fn a_failed_commit_gives_the_operators_partial_staging_back() {
    let tmp = repo();
    let dir = tmp.path();
    // The operator staged one version of a.txt and kept editing it.
    std::fs::write(dir.join("a.txt"), "staged\n").unwrap();
    git_test_ok(dir, &["add", "a.txt"]);
    std::fs::write(dir.join("a.txt"), "worktree\n").unwrap();
    let staged_before = git_test_stdout(dir, &["ls-files", "-s", "a.txt"]);

    let _ = TreeGuard::take(dir).on_error(|| -> anyhow::Result<()> {
        write_recorded(&dir.join("a.txt"), "bumped\n")?;
        record_before_write(&dir.join("b.txt"));
        git_test_ok(dir, &["add", "a.txt", "b.txt"]);
        anyhow::bail!("pre-commit hook refused")
    });
    assert_eq!(read(&dir.join("a.txt")), "worktree\n");
    assert_eq!(
        git_test_stdout(dir, &["ls-files", "-s", "a.txt"]),
        staged_before
    );
    assert_eq!(
        git_test_stdout(dir, &["diff", "--cached", "--name-only"]).trim(),
        "a.txt"
    );
}

#[cfg(unix)]
#[test]
#[serial(tree_guard)]
fn a_put_back_that_fails_goes_on_and_names_what_it_left() {
    let tmp = repo();
    let dir = tmp.path();
    std::fs::create_dir(dir.join("sub")).unwrap();
    std::fs::write(dir.join("sub/c.txt"), "c0\n").unwrap();
    let guard = TreeGuard::take(dir);
    write_recorded(&dir.join("sub/c.txt"), "c1\n").unwrap();
    write_recorded(&dir.join("a.txt"), "a1\n").unwrap();
    // `sub` becomes a file, so sub/c.txt cannot be written back.
    std::fs::remove_dir_all(dir.join("sub")).unwrap();
    std::fs::write(dir.join("sub"), "not a directory").unwrap();
    let outcome = guard.put_back();
    drop(guard);
    assert_eq!(read(&dir.join("a.txt")), "a0\n");
    let note = outcome.note().unwrap();
    assert!(note.starts_with("the run put back "), "{note}");
    assert!(note.contains("a.txt and could not put back "), "{note}");
    assert!(note.contains("c.txt ("), "{note}");
    assert!(note.ends_with("; see `git status`"), "{note}");
}

#[test]
#[serial(tree_guard)]
fn a_panic_in_the_writeback_puts_the_files_back() {
    let tmp = repo();
    let dir = tmp.path().to_path_buf();
    let inner = dir.clone();
    let caught = std::panic::catch_unwind(move || {
        TreeGuard::take(&inner).on_error(|| -> anyhow::Result<()> {
            write_recorded(&inner.join("a.txt"), "a1\n")?;
            panic!("writeback panicked");
        })
    });
    assert!(caught.is_err());
    assert_eq!(read(&dir.join("a.txt")), "a0\n");
}

#[test]
#[serial(tree_guard)]
fn the_exit_path_puts_back_an_open_writeback_once() {
    let tmp = repo();
    let dir = tmp.path();
    let guard = TreeGuard::take(dir);
    write_recorded(&dir.join("a.txt"), "a1\n").unwrap();
    put_back_open_writebacks();
    assert_eq!(read(&dir.join("a.txt")), "a0\n");
    std::fs::write(dir.join("a.txt"), "after\n").unwrap();
    drop(guard);
    assert_eq!(
        read(&dir.join("a.txt")),
        "after\n",
        "a second put-back touches nothing"
    );
}

#[test]
#[serial(tree_guard)]
fn a_writeback_that_succeeds_keeps_its_writes_and_a_write_with_no_guard_is_not_recorded() {
    let tmp = repo();
    let dir = tmp.path();
    TreeGuard::take(dir)
        .on_error(|| write_recorded(&dir.join("a.txt"), "a1\n").map_err(Into::into))
        .unwrap();
    assert_eq!(read(&dir.join("a.txt")), "a1\n");
    write_recorded(&dir.join("b.txt"), "b1\n").unwrap();
    put_back_open_writebacks();
    assert_eq!(read(&dir.join("b.txt")), "b1\n");
}

/// The sources whose writes a version writeback makes: the manifest and
/// lockfile rewrites, the version files and the changelogs.
const WRITEBACK_SOURCES: &[&str] = &[
    "cli/src/commands/bump/",
    "cli/src/commands/changelog_sync.rs",
    "cli/src/commands/tag/",
    "core/src/version_files.rs",
    "stage-build/src/version_sync.rs",
];

/// The rollback runs after a release, never inside a writeback.
const NOT_A_WRITEBACK: &[&str] = &["cli/src/commands/tag/rollback/"];

const WRITE_SPELLINGS: &[&str] = &[
    "fs::write(",
    "atomic_write(",
    "atomic_write_str(",
    "File::create(",
    "OpenOptions::new(",
];

/// Whether `body` writes a file through a spelling the guard does not see:
/// a write with no `record_before_write(` before it.
fn writes_unrecorded(body: &str) -> bool {
    let recorded = body.find("record_before_write(");
    WRITE_SPELLINGS.iter().any(|w| {
        body.match_indices(w)
            .any(|(at, _)| recorded.is_none_or(|r| r > at))
    })
}

#[test]
fn every_writeback_write_is_recorded_before_it_writes() {
    let mut bare = Vec::new();
    let mut recorded = 0;
    for source in crate::test_helpers::test_sources::production_corpus() {
        let path = crate::path_util::slash_display(&source.path);
        let in_scope = WRITEBACK_SOURCES
            .iter()
            .any(|s| path.contains(&format!("crates/{s}")))
            && !NOT_A_WRITEBACK
                .iter()
                .any(|s| path.contains(&format!("crates/{s}")));
        if !in_scope {
            continue;
        }
        for body in &source.bodies {
            recorded += body.matches("write_recorded(").count()
                + body.matches("record_before_write(").count();
            if writes_unrecorded(body) {
                let name = body.lines().next().unwrap_or_default().trim().to_string();
                bare.push(format!("{path}: {name}"));
            }
        }
    }
    assert!(
        bare.is_empty(),
        "a writeback write the guard cannot put back; write through git::write_recorded or call git::record_before_write first:\n{}",
        bare.join("\n")
    );
    assert!(recorded >= 11, "the scan read {recorded} recorded writes");
}

#[test]
fn the_writeback_scan_tells_a_recorded_write_from_a_bare_one() {
    assert!(writes_unrecorded("fn f() { std::fs::write(p, b)?; }"));
    assert!(writes_unrecorded(
        "fn f() { atomic_write_str(&p, &s)?; record_before_write(&p); }"
    ));
    assert!(writes_unrecorded("fn f() { let f = File::create(&p)?; }"));
    assert!(!writes_unrecorded(
        "fn f() { record_before_write(&p); atomic_write_str(&p, &s)?; }"
    ));
    assert!(!writes_unrecorded(
        "fn f() { git::write_recorded(&p, s)?; }"
    ));
    assert!(!writes_unrecorded("fn f() { std::fs::read(&p)?; }"));
}
