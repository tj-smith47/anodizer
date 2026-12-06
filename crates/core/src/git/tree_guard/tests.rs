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
        record_before_write(&dir.join("b.txt"))?;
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
    assert!(note.contains("a.txt; could not put back "), "{note}");
    assert!(note.contains("c.txt ("), "{note}");
    assert!(note.ends_with("; see `git status`"), "{note}");
}

/// A path whose index entries git could not list when the run recorded it
/// gets its bytes back, and the note names the index entry it could not give
/// back with git's words; a path read cleanly beside it is put back whole.
#[test]
#[serial(tree_guard)]
fn an_index_entry_unread_at_its_record_is_named_as_left() {
    let tmp = repo();
    let dir = tmp.path();
    let index = dir.join(".git/index");
    let guard = TreeGuard::take(dir);
    write_recorded(&dir.join("a.txt"), "a1\n").unwrap();
    let saved = std::fs::read(&index).unwrap();
    std::fs::write(&index, "not an index").unwrap();
    write_recorded(&dir.join("b.txt"), "b1\n").unwrap();
    std::fs::write(&index, saved).unwrap();
    let outcome = guard.put_back();
    drop(guard);
    assert_eq!(read(&dir.join("a.txt")), "a0\n");
    assert_eq!(read(&dir.join("b.txt")), "b0\n");
    let note = outcome.note().unwrap();
    assert!(note.starts_with("the run put back "), "{note}");
    assert!(note.contains("a.txt; could not put back "), "{note}");
    assert!(
        note.contains(
            "b.txt (the file is put back; index entry: could not read it when the run recorded it ("
        ),
        "{note}"
    );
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

#[test]
#[serial(tree_guard)]
fn a_write_after_the_exit_path_put_back_is_refused_and_the_file_stays_put_back() {
    let tmp = repo();
    let dir = tmp.path();
    let guard = TreeGuard::take(dir);
    record_before_write(&dir.join("a.txt")).unwrap();
    // The exit path runs on the signal watcher's thread, not the writeback's.
    std::thread::spawn(put_back_open_writebacks).join().unwrap();
    let err = write_recorded(&dir.join("a.txt"), "a1\n").unwrap_err();
    assert!(err.to_string().contains("the run is ending"), "{err}");
    assert!(record_before_write(&dir.join("b.txt")).is_err());
    assert_eq!(read(&dir.join("a.txt")), "a0\n");
    drop(guard);
    assert_eq!(read(&dir.join("a.txt")), "a0\n");
}

#[test]
#[serial(tree_guard)]
fn the_exit_path_put_back_waits_for_a_write_in_progress_and_puts_it_back() {
    let tmp = repo();
    let dir = tmp.path();
    let guard = TreeGuard::take(dir);
    let (started, start) = std::sync::mpsc::channel();
    let exit_path = std::thread::spawn(move || {
        start.recv().unwrap();
        put_back_open_writebacks();
    });
    write_recorded_with(&dir.join("a.txt"), |p| {
        started.send(()).unwrap();
        // The put-back is waiting for the guard while this write runs.
        std::thread::sleep(std::time::Duration::from_millis(300));
        std::fs::write(p, "a1\n")
    })
    .unwrap();
    exit_path.join().unwrap();
    assert_eq!(read(&dir.join("a.txt")), "a0\n");
    drop(guard);
}

#[test]
#[serial(tree_guard)]
fn an_intent_to_add_entry_and_an_unmerged_path_get_their_index_entries_back() {
    let tmp = repo();
    let dir = tmp.path();
    git_test_ok(dir, &["checkout", "-q", "-b", "other"]);
    std::fs::write(dir.join("a.txt"), "other\n").unwrap();
    git_test_ok(dir, &["commit", "-q", "-am", "other"]);
    git_test_ok(dir, &["checkout", "-q", "master"]);
    std::fs::write(dir.join("a.txt"), "mine\n").unwrap();
    git_test_ok(dir, &["commit", "-q", "-am", "mine"]);
    let merge = crate::test_helpers::spawn::git_test_output(dir, &["merge", "other"]);
    assert!(!merge.status.success(), "the merge conflicts");
    std::fs::write(dir.join("new.txt"), "n0\n").unwrap();
    git_test_ok(dir, &["add", "-N", "new.txt"]);
    let index_before = git_test_stdout(dir, &["ls-files", "-s"]);
    let status_before = git_test_stdout(dir, &["status", "--porcelain"]);

    let _ = TreeGuard::take(dir).on_error(|| -> anyhow::Result<()> {
        write_recorded(&dir.join("a.txt"), "bumped\n")?;
        write_recorded(&dir.join("new.txt"), "bumped\n")?;
        git_test_ok(dir, &["add", "a.txt", "new.txt"]);
        anyhow::bail!("pre-commit hook refused")
    });
    assert_eq!(git_test_stdout(dir, &["ls-files", "-s"]), index_before);
    assert_eq!(
        git_test_stdout(dir, &["status", "--porcelain"]),
        status_before
    );
}

#[test]
fn the_index_reader_keeps_every_stage_and_the_intent_to_add_flag() {
    let debug = |flags: &str| {
        format!(
            "  ctime: 0:0\n  mtime: 0:0\n  dev: 0\tino: 0\n  uid: 0\tgid: 0\n  size: 0\tflags: {flags}\n"
        )
    };
    let text = format!(
        "100644 aaaa 1\ta.txt\0{}100644 bbbb 2\ta.txt\0{}100644 e69d 0\tn [x].txt\0{}",
        debug("1000"),
        debug("2000"),
        debug("20004000")
    );
    let index = parse_index(&text);
    let a = &index["a.txt"];
    assert_eq!(a.len(), 2);
    assert_eq!((a[0].stage.as_str(), a[1].stage.as_str()), ("1", "2"));
    assert!(!a[0].intent_to_add);
    let n = &index["n [x].txt"];
    assert_eq!(n.len(), 1);
    assert!(n[0].intent_to_add);
    assert_eq!(n[0].oid, "e69d");
}

#[test]
#[serial(tree_guard)]
fn a_commit_of_a_file_edited_before_or_after_the_writeback_is_named_and_a_clean_or_new_one_is_not()
{
    let tmp = repo();
    let dir = tmp.path();
    std::fs::write(dir.join("a.txt"), "unstaged edit\n").unwrap();
    std::fs::write(dir.join("b.txt"), "staged edit\n").unwrap();
    git_test_ok(dir, &["add", "b.txt"]);
    std::fs::create_dir(dir.join("[v]")).unwrap();
    std::fs::write(dir.join("[v]/c.txt"), "c0\n").unwrap();
    std::fs::create_dir(dir.join("v")).unwrap();
    std::fs::write(dir.join("v/c.txt"), "c0\n").unwrap();
    git_test_ok(dir, &["add", "--", ":(literal)[v]/c.txt", "v/c.txt"]);
    git_test_ok(
        dir,
        &[
            "commit",
            "-q",
            "-m",
            "c",
            "--",
            ":(literal)[v]/c.txt",
            "v/c.txt",
        ],
    );
    // `[v]/c.txt` is clean; a glob read of it would see the edit in v/c.txt.
    std::fs::write(dir.join("v/c.txt"), "edit\n").unwrap();
    std::fs::write(dir.join("ita.txt"), "draft\n").unwrap();
    git_test_ok(dir, &["add", "-N", "ita.txt"]);
    std::fs::write(dir.join("added.txt"), "draft\n").unwrap();
    git_test_ok(dir, &["add", "added.txt"]);
    std::fs::write(dir.join("later.txt"), "l0\n").unwrap();
    git_test_ok(dir, &["add", "later.txt"]);
    git_test_ok(dir, &["commit", "-q", "-m", "l", "--", "later.txt"]);
    let files = [
        "a.txt",
        "b.txt",
        "[v]/c.txt",
        "new.txt",
        "ita.txt",
        "added.txt",
        "later.txt",
    ];
    let guard = TreeGuard::take(dir);
    for f in files {
        write_recorded(&dir.join(f), "bumped\n").unwrap();
    }
    // Something else writes after the writeback did.
    std::fs::write(dir.join("later.txt"), "bumped\nand an edit\n").unwrap();
    let paths: Vec<PathBuf> = files.iter().map(|f| dir.join(f)).collect();
    let abs = |f: &str| std::path::absolute(dir.join(f)).unwrap();
    assert_eq!(
        edits_the_run_did_not_make(&paths),
        vec![
            (abs("a.txt"), ForeignEdit::BeforeTheWriteback),
            (abs("b.txt"), ForeignEdit::BeforeTheWriteback),
            (abs("ita.txt"), ForeignEdit::BeforeTheWriteback),
            (abs("added.txt"), ForeignEdit::BeforeTheWriteback),
            (abs("later.txt"), ForeignEdit::DuringTheRun),
        ]
    );
    // The put-back leaves the later change where it is and gives every
    // other file its bytes back.
    let outcome = guard.put_back();
    assert_eq!(read(&dir.join("later.txt")), "bumped\nand an edit\n");
    assert!(
        outcome
            .left
            .iter()
            .any(|(p, why)| p == &abs("later.txt")
                && why.starts_with("changed after the run wrote it")),
        "{outcome:?}"
    );
    assert_eq!(read(&dir.join("a.txt")), "unstaged edit\n");
    assert_eq!(read(&dir.join("ita.txt")), "draft\n");
    assert!(!dir.join("new.txt").exists());
    drop(guard);
}

/// Writes a version writeback reaches that the guard need not put back,
/// each as (path suffix, function, reason).
const NOT_A_WRITEBACK_WRITE: &[(&str, &str, &str)] = &[(
    "cli/src/commands/changelog_sync.rs",
    "persist_update",
    "creates the parent directory of a changelog it then writes through write_recorded; a put-back removes the file, and git reports no change for the empty directory left",
)];

/// The real writeback: every write it reaches records its file first.
fn guarded_scan(
    sources: &[(String, String, Vec<String>)],
    allowed: &[(&str, &str, &str)],
) -> crate::test_helpers::file_writes::WritebackScan {
    use crate::test_helpers::file_writes::{GUARDED_WRITEBACK_CALL, WritebackPass, writeback_scan};
    writeback_scan(
        sources,
        &WritebackPass {
            root: GUARDED_WRITEBACK_CALL,
            accepted: &|_, _| false,
            runs: &|_, _| true,
        },
        allowed,
    )
}

/// Every file a version writeback writes in process is written through
/// the guard, which records it under its lock (`write_recorded`, or the
/// closure of `write_recorded_with` writing the path it is handed), so a
/// failure, a panic or a signal puts it back. The scope is derived from the
/// code: every closure handed to `guard_the_writeback` and every function it
/// reaches by name.
#[test]
fn every_writeback_write_is_recorded_before_it_writes() {
    let sources: Vec<(String, String, Vec<String>)> =
        crate::test_helpers::test_sources::production_corpus()
            .iter()
            .filter_map(|s| {
                let path = crate::path_util::slash_display(&s.path);
                let rel = path
                    .rfind("crates/")
                    .map_or(path.clone(), |i| path[i + "crates/".len()..].to_string());
                (!rel.contains("/src/test_helpers/") && !rel.starts_with("xtask/"))
                    .then(|| (rel, s.text.clone(), s.bodies.clone()))
            })
            .collect();
    let scan = guarded_scan(&sources, NOT_A_WRITEBACK_WRITE);
    assert!(
        scan.unread_arguments.is_empty(),
        "a guarded writeback takes a last argument that runs before the guard is \
         taken; hand it a closure literal or the name of a local closure:\n{}",
        scan.unread_arguments.join("\n")
    );
    assert!(
        scan.bare.is_empty(),
        "a version writeback writes a file the guard cannot put back; write it through \
         git::write_recorded or git::write_recorded_with, or list it with its reason:\n{}",
        scan.bare.join("\n")
    );
    assert!(scan.stale.is_empty(), "stale entries: {:?}", scan.stale);
    for expected in [
        "cli/src/commands/bump/cargo_edit.rs apply_plan",
        "cli/src/commands/changelog_sync.rs",
        "core/src/version_files.rs",
        "stage-build/src/version_sync.rs",
        "cli/src/commands/tag/mod.rs refresh_cargo_lock",
    ] {
        assert!(
            scan.read.iter().any(|r| r.starts_with(expected)),
            "the scan never reached {expected}: {:#?}",
            scan.read
        );
    }
    assert!(
        scan.recorded >= 11,
        "the scan read {} recorded writes over {:#?}",
        scan.recorded,
        scan.read
    );
}

#[test]
fn the_writeback_scan_follows_the_guarded_closure_and_tells_a_recorded_write_from_a_bare_one() {
    let source = |path: &str, whole: &str, bodies: &[&str]| {
        (
            path.to_string(),
            whole.to_string(),
            bodies.iter().map(ToString::to_string).collect::<Vec<_>>(),
        )
    };
    let scan_of = |root: &str, helper: &str| {
        guarded_scan(
            &[
                source("cli/src/a.rs", "", &[root]),
                source("cli/src/b.rs", "", &[helper]),
                // A namesake in a crate the caller does not name is not reached.
                source(
                    "other/src/c.rs",
                    "",
                    &["fn helper(p: &Path) { std::fs::write(p, b)?; }"],
                ),
            ],
            &[],
        )
    };
    let root = "fn run() { std::fs::write(&outside, b)?; guard_the_writeback(root, || { helper(&p)?; Ok(()) })?; }";
    for (helper, bare) in [
        ("fn helper(p: &Path) { std::fs::write(p, b)?; }", true),
        ("fn helper(p: &Path) { atomic_write_str(p, s)?; }", true),
        ("fn helper(p: &Path) { let f = File::create(p)?; }", true),
        ("fn helper(p: &Path) { std::fs::rename(&tmp, p)?; }", true),
        ("fn helper(p: &Path) { std::fs::copy(&tmp, p)?; }", true),
        ("fn helper(p: &Path) { tmp.persist(p)?; }", true),
        (
            "fn helper(p: &Path) { record_before_write(p)?; atomic_write_str(p, s)?; }",
            true,
        ),
        (
            "fn helper(p: &Path) { write_recorded_with(p, |q| atomic_write_str(other, s))?; }",
            true,
        ),
        (
            "fn helper(p: &Path) { write_recorded_with(p, |q| atomic_write_str(q, s))?; }",
            false,
        ),
        (
            "fn helper(p: &Path) { write_recorded_with(p, |q| std::fs::write(&q, s))?; }",
            false,
        ),
        ("fn helper(p: &Path) { git::write_recorded(p, s)?; }", false),
        ("fn helper(p: &Path) { std::fs::read(p)?; }", false),
    ] {
        let scan = scan_of(root, helper);
        assert_eq!(
            scan.bare == ["cli/src/b.rs helper"],
            bare,
            "{helper}: {:?}",
            scan.bare
        );
        assert!(
            !scan.read.iter().any(|r| r.starts_with("other/")),
            "{:?}",
            scan.read
        );
    }
    // A write in the closure itself is read; the write before the guard is not.
    let scan = scan_of(
        "fn run() { guard_the_writeback(root, || { std::fs::write(&p, b)?; Ok(()) })?; }",
        "fn helper() {}",
    );
    assert_eq!(scan.bare, ["cli/src/a.rs run"]);
    // A last argument evaluated before the guard is taken is named.
    for (call, unread) in [
        ("guard_the_writeback(root, make(root)?)", true),
        ("guard_the_writeback(root, { write(log)?; &write })", true),
        ("guard_the_writeback(root, &write)", false),
        ("guard_the_writeback(root, move || write(log))", false),
    ] {
        let run = format!("fn run() {{ {call}?; }}");
        let scan = guarded_scan(&[source("cli/src/a.rs", "", &[&run])], &[]);
        let want: &[&str] = if unread { &["cli/src/a.rs run"] } else { &[] };
        assert_eq!(scan.unread_arguments, want, "{call}");
    }
    // A closure bound in the body and called from the guard is read in
    // place of a function of the same name.
    for (closure, bare) in [
        ("std::fs::write(&p, b)?;", true),
        ("git::write_recorded(&p, b)?;", false),
    ] {
        let run = format!(
            "fn run() {{ let write = |log: &L| -> Result<()> {{ {closure} Ok(()) }}; guard_the_writeback(root, || write(log))?; }}"
        );
        let scan = guarded_scan(
            &[
                source("cli/src/a.rs", "", &[&run]),
                source(
                    "cli/src/b.rs",
                    "",
                    &["fn write(p: &Path) { std::fs::write(p, b)?; }"],
                ),
            ],
            &[],
        );
        let want: &[&str] = if bare { &["cli/src/a.rs run"] } else { &[] };
        assert_eq!(scan.bare, want, "{closure}");
    }
    let scan = guarded_scan(
        &[
            source("cli/src/a.rs", "", &[root]),
            source(
                "cli/src/b.rs",
                "",
                &["fn helper(p: &Path) { std::fs::write(p, b)?; }"],
            ),
        ],
        &[("cli/src/b.rs", "helper", "a reason")],
    );
    assert!(scan.bare.is_empty() && scan.stale.is_empty());
    let scan = guarded_scan(
        &[source("cli/src/a.rs", "", &[root])],
        &[("cli/src/b.rs", "helper", "a reason")],
    );
    assert_eq!(scan.stale, ["cli/src/b.rs helper"]);
}

#[test]
fn every_porcelain_code_reads_as_its_edit_state() {
    use EditState::*;
    let table: &[(&str, Option<EditState>)] = &[
        (" M", Some(Unstaged)),
        (" T", Some(Unstaged)),
        (" D", Some(Unstaged)),
        (" R", Some(Unstaged)),
        (" C", Some(Unstaged)),
        ("M ", Some(Staged)),
        ("T ", Some(Staged)),
        ("D ", Some(Staged)),
        ("R ", Some(Renamed)),
        ("C ", Some(NewlyStaged)),
        ("MM", Some(StagedAndUnstaged)),
        ("MT", Some(StagedAndUnstaged)),
        ("MD", Some(StagedAndUnstaged)),
        ("TM", Some(StagedAndUnstaged)),
        ("TT", Some(StagedAndUnstaged)),
        ("TD", Some(StagedAndUnstaged)),
        ("RM", Some(Renamed)),
        ("RT", Some(Renamed)),
        ("RD", Some(Renamed)),
        ("CM", Some(NewlyStaged)),
        ("CT", Some(NewlyStaged)),
        ("CD", Some(NewlyStaged)),
        ("DD", Some(Unmerged)),
        ("AU", Some(Unmerged)),
        ("UD", Some(Unmerged)),
        ("UA", Some(Unmerged)),
        ("DU", Some(Unmerged)),
        ("AA", Some(Unmerged)),
        ("UU", Some(Unmerged)),
        ("A ", Some(NewlyStaged)),
        ("AM", Some(NewlyStaged)),
        ("AT", Some(NewlyStaged)),
        ("AD", Some(NewlyStaged)),
        (" A", Some(IntentToAdd)),
        ("??", Some(Untracked)),
        ("!!", None),
        ("  ", None),
        ("", None),
    ];
    for (code, want) in table {
        assert_eq!(EditState::from_porcelain(code), *want, "code {code:?}");
    }
}

#[test]
#[serial(tree_guard)]
fn a_plan_pass_writes_nothing_and_names_each_edited_file_with_its_state() {
    let tmp = repo();
    let dir = tmp.path();
    std::fs::write(dir.join("c.txt"), "c0\n").unwrap();
    git_test_ok(dir, &["add", "c.txt"]);
    git_test_ok(dir, &["commit", "-q", "-m", "c"]);
    std::fs::write(dir.join("a.txt"), "unstaged edit\n").unwrap();
    std::fs::write(dir.join("b.txt"), "staged edit\n").unwrap();
    git_test_ok(dir, &["add", "b.txt"]);
    std::fs::write(dir.join("c.txt"), "staged\n").unwrap();
    git_test_ok(dir, &["add", "c.txt"]);
    std::fs::write(dir.join("c.txt"), "and unstaged\n").unwrap();
    std::fs::write(dir.join("d.txt"), "draft\n").unwrap();
    git_test_ok(dir, &["add", "-N", "d.txt"]);
    std::fs::write(dir.join("e.txt"), "draft\n").unwrap();
    git_test_ok(dir, &["add", "e.txt"]);
    let index_before = git_test_stdout(dir, &["ls-files", "-s"]);
    let (result, edits) = TreeGuard::plan(dir, || -> anyhow::Result<()> {
        assert!(planning());
        for f in ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt", "new.txt"] {
            write_recorded(&dir.join(f), "bumped\n")?;
        }
        Ok(())
    });
    result.unwrap();
    assert!(!planning());
    assert_eq!(read(&dir.join("a.txt")), "unstaged edit\n");
    assert_eq!(read(&dir.join("b.txt")), "staged edit\n");
    assert_eq!(read(&dir.join("c.txt")), "and unstaged\n");
    assert!(!dir.join("new.txt").exists());
    assert_eq!(git_test_stdout(dir, &["ls-files", "-s"]), index_before);
    let abs = |f: &str| std::path::absolute(dir.join(f)).unwrap();
    assert_eq!(
        edits,
        vec![
            (abs("a.txt"), EditState::Unstaged),
            (abs("b.txt"), EditState::Staged),
            (abs("c.txt"), EditState::StagedAndUnstaged),
            (abs("d.txt"), EditState::IntentToAdd),
            (abs("e.txt"), EditState::NewlyStaged),
        ]
    );
    let refusal = uncommitted_edits_refusal(&edits).unwrap();
    let shown = |f: &str| crate::path_util::display_resolved(&abs(f));
    assert_eq!(
        refusal,
        format!(
            "the version writeback would write over uncommitted changes, so nothing was written: {} (unstaged), {} (staged), {} (staged and unstaged), {} (intent-to-add), {} (newly staged); commit or stash them, then run again",
            shown("a.txt"),
            shown("b.txt"),
            shown("c.txt"),
            shown("d.txt"),
            shown("e.txt")
        )
    );
    assert_eq!(uncommitted_edits_refusal(&[]), None);
}

#[test]
#[serial(tree_guard)]
fn a_path_left_unmerged_by_a_merge_is_an_edit_whatever_its_code() {
    let tmp = repo();
    let dir = tmp.path();
    git_test_ok(dir, &["checkout", "-q", "-b", "side"]);
    std::fs::write(dir.join("a.txt"), "side\n").unwrap();
    std::fs::write(dir.join("both.txt"), "side\n").unwrap();
    git_test_ok(dir, &["add", "a.txt", "both.txt"]);
    git_test_ok(dir, &["commit", "-q", "-m", "side"]);
    git_test_ok(dir, &["checkout", "-q", "master"]);
    std::fs::write(dir.join("a.txt"), "master\n").unwrap();
    std::fs::write(dir.join("both.txt"), "master\n").unwrap();
    git_test_ok(dir, &["add", "a.txt", "both.txt"]);
    git_test_ok(dir, &["commit", "-q", "-m", "master"]);
    // The merge stops on both conflicts: a.txt is UU and both.txt AA.
    let merge = crate::test_helpers::spawn::git_test_output(dir, &["merge", "-q", "side"]);
    assert!(!merge.status.success());
    let status = git_test_stdout(dir, &["status", "--porcelain"]);
    assert!(status.contains("UU a.txt"), "{status}");
    assert!(status.contains("AA both.txt"), "{status}");
    let (result, edits) = TreeGuard::plan(dir, || -> anyhow::Result<()> {
        write_recorded(&dir.join("a.txt"), "bumped\n")?;
        write_recorded(&dir.join("both.txt"), "bumped\n")?;
        Ok(())
    });
    result.unwrap();
    let states: Vec<EditState> = edits.iter().map(|(_, s)| *s).collect();
    assert_eq!(states, vec![EditState::Unmerged, EditState::Unmerged]);
    assert!(
        uncommitted_edits_refusal(&edits)
            .unwrap()
            .contains("both.txt (unmerged: a merge conflict)")
    );
}

#[test]
#[serial(tree_guard)]
fn an_untracked_or_renamed_file_is_an_edit_and_an_untracked_lockfile_is_not() {
    let tmp = repo();
    let dir = tmp.path();
    std::fs::write(dir.join("u.txt"), "draft\n").unwrap();
    std::fs::create_dir(dir.join("new")).unwrap();
    std::fs::write(dir.join("new/deep.txt"), "draft\n").unwrap();
    std::fs::write(dir.join("Cargo.lock"), "lock\n").unwrap();
    git_test_ok(dir, &["mv", "a.txt", "renamed.txt"]);
    std::fs::write(dir.join("copied.txt"), "b0\n").unwrap();
    git_test_ok(dir, &["add", "copied.txt"]);
    let (result, edits) = TreeGuard::plan(dir, || -> anyhow::Result<()> {
        for f in [
            "u.txt",
            "new/deep.txt",
            "Cargo.lock",
            "renamed.txt",
            "copied.txt",
            "created.txt",
        ] {
            write_recorded(&dir.join(f), "bumped\n")?;
        }
        Ok(())
    });
    result.unwrap();
    let abs = |f: &str| std::path::absolute(dir.join(f)).unwrap();
    assert_eq!(
        edits,
        vec![
            (abs("u.txt"), EditState::Untracked),
            (abs("new/deep.txt"), EditState::Untracked),
            (abs("renamed.txt"), EditState::Renamed),
            (abs("copied.txt"), EditState::NewlyStaged),
        ]
    );
    let refusal = uncommitted_edits_refusal(&edits).unwrap();
    assert!(refusal.contains("u.txt (untracked)"), "{refusal}");
    assert!(refusal.contains("renamed.txt (renamed)"), "{refusal}");
}

/// A repository with `install.md` committed over five lines, the run's
/// edit on the first.
fn install_repo() -> tempfile::TempDir {
    let tmp = repo();
    let dir = tmp.path();
    std::fs::write(dir.join("install.md"), "install 1.0.0 here\n2\n3\n4\n5\n").unwrap();
    git_test_ok(dir, &["add", "install.md"]);
    git_test_ok(dir, &["commit", "-q", "-m", "install"]);
    tmp
}

fn index_oid(dir: &Path, rel: &str) -> String {
    git_test_stdout(dir, &["ls-files", "-s", "--", rel])
        .split(' ')
        .nth(1)
        .unwrap_or_default()
        .to_string()
}

#[test]
#[serial(tree_guard)]
fn a_change_made_after_the_write_is_kept_and_the_runs_rewrite_undone_staged_or_not() {
    for staged in [false, true] {
        let tmp = install_repo();
        let dir = tmp.path();
        let path = dir.join("install.md");
        let head_oid = index_oid(dir, "install.md");
        let guard = TreeGuard::take(dir);
        write_recorded(&path, "install 1.0.1 here\n2\n3\n4\n5\n").unwrap();
        // The operator edits a line away from the run's own.
        std::fs::write(&path, "install 1.0.1 here\n2\n3\n4\n5\nand a note\n").unwrap();
        if staged {
            git_test_ok(dir, &["add", "install.md"]);
        }
        let outcome = guard.put_back();
        drop(guard);
        assert_eq!(read(&path), "install 1.0.0 here\n2\n3\n4\n5\nand a note\n");
        let abs = std::path::absolute(&path).unwrap();
        assert_eq!(outcome.merged, vec![abs], "staged {staged}: {outcome:?}");
        assert!(
            outcome.restored.is_empty() && outcome.left.is_empty(),
            "{outcome:?}"
        );
        let note = outcome.note().unwrap();
        assert_eq!(
            note,
            format!(
                "the run undid its rewrite of {} and kept the change made after it; see `git status`",
                crate::path_util::display_resolved(&path)
            )
        );
        // A staged change stays staged, now without the run's edit; an
        // unstaged one leaves the index at HEAD.
        let oid = index_oid(dir, "install.md");
        if staged {
            assert_eq!(
                oid,
                git_test_stdout(dir, &["hash-object", "install.md"]).trim()
            );
            assert_ne!(oid, head_oid);
        } else {
            assert_eq!(oid, head_oid);
        }
    }
}

#[test]
#[serial(tree_guard)]
fn a_change_beside_the_runs_own_edit_is_left_naming_the_runs_line() {
    let tmp = install_repo();
    let dir = tmp.path();
    let path = dir.join("install.md");
    std::fs::write(dir.join("one.md"), "install 1.0.0 here\n").unwrap();
    git_test_ok(dir, &["add", "one.md"]);
    git_test_ok(dir, &["commit", "-q", "-m", "one"]);
    let guard = TreeGuard::take(dir);
    write_recorded(&dir.join("one.md"), "install 1.0.1 here\n").unwrap();
    write_recorded(&dir.join("created.md"), "made by the run\n").unwrap();
    write_recorded(&path, "install 1.0.1 here\n2\n3\n4\n5\n").unwrap();
    std::fs::write(dir.join("one.md"), "install 1.0.1 here\nappended\n").unwrap();
    std::fs::write(dir.join("created.md"), "made by the run\nedited\n").unwrap();
    std::fs::remove_file(&path).unwrap();
    let outcome = guard.put_back();
    drop(guard);
    assert_eq!(read(&dir.join("one.md")), "install 1.0.1 here\nappended\n");
    assert_eq!(read(&dir.join("created.md")), "made by the run\nedited\n");
    assert!(!path.exists());
    let why = |f: &str| {
        let abs = std::path::absolute(dir.join(f)).unwrap();
        outcome
            .left
            .iter()
            .find(|(p, _)| *p == abs)
            .map(|(_, w)| w.clone())
            .unwrap_or_default()
    };
    assert_eq!(
        why("one.md"),
        "changed after the run wrote it on or next to the run's own edit, so it is kept as it is, still holding the run's `install 1.0.1 here`"
    );
    assert_eq!(
        why("created.md"),
        "created by the run and changed after it, so it is kept"
    );
    assert_eq!(
        why("install.md"),
        "removed after the run wrote it, so it stays removed"
    );
    assert!(
        outcome.restored.is_empty() && outcome.merged.is_empty(),
        "{outcome:?}"
    );
    let note = outcome.note().unwrap();
    assert!(note.starts_with("the run could not put back "), "{note}");
    assert!(note.ends_with("; see `git status`"), "{note}");
}

#[test]
#[serial(tree_guard)]
fn a_file_the_plan_found_clean_and_the_run_found_edited_changed_during_the_run() {
    let tmp = repo();
    let dir = tmp.path();
    let (result, edits) = TreeGuard::plan(dir, || -> anyhow::Result<()> {
        write_recorded(&dir.join("a.txt"), "bumped\n")?;
        Ok(())
    });
    result.unwrap();
    assert!(edits.is_empty());
    // A tool the run starts edits the file before the writeback reaches it.
    std::fs::write(dir.join("a.txt"), "edited by cargo\n").unwrap();
    std::fs::write(dir.join("b.txt"), "edited before\n").unwrap();
    let guard = TreeGuard::take(dir);
    write_recorded(&dir.join("a.txt"), "bumped\n").unwrap();
    write_recorded(&dir.join("b.txt"), "bumped\n").unwrap();
    let abs = |f: &str| std::path::absolute(dir.join(f)).unwrap();
    assert_eq!(
        edits_the_run_did_not_make(&[dir.join("a.txt"), dir.join("b.txt")]),
        vec![
            (abs("a.txt"), ForeignEdit::DuringTheRun),
            (abs("b.txt"), ForeignEdit::BeforeTheWriteback),
        ]
    );
    drop(guard);
}

/// A file staged while the run went on, before the run first wrote it,
/// keeps that staging when the run puts it back: the run changes the
/// index only by staging what it wrote.
#[test]
#[serial(tree_guard)]
fn a_file_staged_during_the_run_before_its_write_keeps_its_staging() {
    let tmp = install_repo();
    let dir = tmp.path();
    std::fs::write(dir.join("first.md"), "first 1.0.0\n").unwrap();
    git_test_ok(dir, &["add", "first.md"]);
    git_test_ok(dir, &["commit", "-q", "-m", "first"]);
    let path = dir.join("install.md");
    let guard = TreeGuard::take(dir);
    write_recorded(&dir.join("first.md"), "first 1.0.1\n").unwrap();
    std::fs::write(
        &path,
        "install 1.0.0 here\n2\n3\n4\n5\nstaged by the operator\n",
    )
    .unwrap();
    git_test_ok(dir, &["add", "install.md"]);
    let staged = index_oid(dir, "install.md");
    write_recorded(
        &path,
        "install 1.0.1 here\n2\n3\n4\n5\nstaged by the operator\n",
    )
    .unwrap();
    let outcome = guard.put_back();
    drop(guard);
    assert_eq!(
        read(&path),
        "install 1.0.0 here\n2\n3\n4\n5\nstaged by the operator\n"
    );
    assert_eq!(read(&dir.join("first.md")), "first 1.0.0\n");
    assert_eq!(index_oid(dir, "install.md"), staged, "{outcome:?}");
    assert!(outcome.left.is_empty(), "{outcome:?}");
}

/// The staged blob of `rel`, as text.
fn staged_text(dir: &Path, rel: &str) -> String {
    git_test_stdout(dir, &["show", &format!(":{rel}")])
}

/// After any put-back the index holds none of the run's rewrite: neither
/// `git diff --cached` nor `git diff` carries the run's version.
fn assert_no_bump_left(dir: &Path) {
    let cached = git_test_stdout(dir, &["diff", "--cached"]);
    let worktree = git_test_stdout(dir, &["diff"]);
    assert!(!cached.contains("1.0.1"), "staged: {cached}");
    assert!(!worktree.contains("1.0.1"), "unstaged: {worktree}");
}

/// A change staged while the run went on, with more edits left unstaged
/// after it, keeps that staging with the run's rewrite taken out of the
/// staged copy as well as the file.
#[test]
#[serial(tree_guard)]
fn a_change_staged_during_the_run_then_edited_again_keeps_its_staging_without_the_runs_rewrite() {
    let tmp = install_repo();
    let dir = tmp.path();
    let path = dir.join("install.md");
    let guard = TreeGuard::take(dir);
    write_recorded(&path, "install 1.0.1 here\n2\n3\n4\n5\n").unwrap();
    std::fs::write(&path, "install 1.0.1 here\n2\n3\n4\n5\nstaged\n").unwrap();
    git_test_ok(dir, &["add", "install.md"]);
    std::fs::write(&path, "install 1.0.1 here\n2\n3\nfour\n5\nstaged\n").unwrap();
    let abs = std::path::absolute(&path).unwrap();
    assert_eq!(
        edits_the_run_did_not_make(std::slice::from_ref(&path)),
        vec![(abs.clone(), ForeignEdit::DuringTheRun)]
    );
    let outcome = guard.put_back();
    drop(guard);
    assert_eq!(read(&path), "install 1.0.0 here\n2\n3\nfour\n5\nstaged\n");
    assert_eq!(
        staged_text(dir, "install.md"),
        "install 1.0.0 here\n2\n3\n4\n5\nstaged"
    );
    assert_eq!(outcome.merged, vec![abs], "{outcome:?}");
    assert_no_bump_left(dir);
}

/// Under `core.autocrlf` (Git for Windows' default) the staged copy is
/// merged as the index stores it, so a staged change away from the run's
/// line keeps its staging without the run's rewrite.
#[test]
#[serial(tree_guard)]
fn a_staged_change_under_autocrlf_keeps_its_staging_without_the_runs_rewrite() {
    let tmp = install_repo();
    let dir = tmp.path();
    git_test_ok(dir, &["config", "core.autocrlf", "true"]);
    let path = dir.join("install.md");
    let guard = TreeGuard::take(dir);
    write_recorded(&path, "install 1.0.1 here\n2\n3\n4\n5\n").unwrap();
    std::fs::write(&path, "install 1.0.1 here\n2\n3\n4\n5\nstaged\n").unwrap();
    git_test_ok(dir, &["add", "install.md"]);
    let outcome = guard.put_back();
    drop(guard);
    let abs = std::path::absolute(&path).unwrap();
    assert_eq!(outcome.merged, vec![abs], "{outcome:?}");
    assert_eq!(
        staged_text(dir, "install.md"),
        "install 1.0.0 here\n2\n3\n4\n5\nstaged"
    );
    assert_no_bump_left(dir);
}

/// A change staged while the run went on without touching the file (`git
/// add -p` of a hunk) is a change the run did not make, and a put-back
/// keeps it staged without the run's rewrite.
#[test]
#[serial(tree_guard)]
fn a_change_staged_without_touching_the_file_is_named_and_kept_staged() {
    let tmp = install_repo();
    let dir = tmp.path();
    let path = dir.join("install.md");
    let guard = TreeGuard::take(dir);
    write_recorded(&path, "install 1.0.1 here\n2\n3\n4\n5\n").unwrap();
    let tmp_blob = dir.join(".blob");
    std::fs::write(&tmp_blob, "install 1.0.1 here\n2\n3\nFOUR\n5\n").unwrap();
    let oid = git_test_stdout(dir, &["hash-object", "-w", ".blob"]);
    std::fs::remove_file(&tmp_blob).unwrap();
    git_test_ok(
        dir,
        &[
            "update-index",
            "--cacheinfo",
            &format!("100644,{},install.md", oid.trim()),
        ],
    );
    let abs = std::path::absolute(&path).unwrap();
    assert_eq!(
        edits_the_run_did_not_make(std::slice::from_ref(&path)),
        vec![(abs.clone(), ForeignEdit::DuringTheRun)]
    );
    let outcome = guard.put_back();
    drop(guard);
    assert_eq!(read(&path), "install 1.0.0 here\n2\n3\n4\n5\n");
    assert_eq!(
        staged_text(dir, "install.md"),
        "install 1.0.0 here\n2\n3\nFOUR\n5"
    );
    assert_eq!(outcome.restored, vec![abs], "{outcome:?}");
    assert_no_bump_left(dir);
}

/// A staged change on the line next to the run's conflicts with it: the
/// index gets back what it held before the run and the note names the
/// staged blob, so the run's version is never left staged.
#[test]
#[serial(tree_guard)]
fn a_staged_change_next_to_the_runs_line_gives_the_index_back_and_names_the_staged_blob() {
    let tmp = install_repo();
    let dir = tmp.path();
    let path = dir.join("install.md");
    let head = index_oid(dir, "install.md");
    let guard = TreeGuard::take(dir);
    write_recorded(&path, "install 1.0.1 here\n2\n3\n4\n5\n").unwrap();
    std::fs::write(&path, "install 1.0.1 here\nTWO\n3\n4\n5\n").unwrap();
    git_test_ok(dir, &["add", "install.md"]);
    let staged = index_oid(dir, "install.md");
    let outcome = guard.put_back();
    drop(guard);
    assert_eq!(index_oid(dir, "install.md"), head);
    assert_eq!(read(&path), "install 1.0.1 here\nTWO\n3\n4\n5\n");
    let abs = std::path::absolute(&path).unwrap();
    let why = &outcome.left.iter().find(|(p, _)| *p == abs).unwrap().1;
    assert_eq!(
        why,
        &format!(
            "changed after the run wrote it on or next to the run's own edit, so it is kept as it is, still holding the run's `install 1.0.1 here`; index entry: what was staged during the run changed the run's own lines, so the index holds what it held before the run; the staged copy is blob {staged} (`git cat-file -p {staged}`)"
        )
    );
    assert!(!git_test_stdout(dir, &["diff", "--cached"]).contains("1.0.1"));
}

/// git counts a change on the line next to the run's edit as a conflict and
/// merges one a line further away: the first is left naming the run's
/// line, the second has the run's edit taken out.
#[test]
#[serial(tree_guard)]
fn a_change_next_to_the_runs_line_is_left_and_one_a_line_away_is_merged() {
    for (edit, merged) in [
        ("install 1.0.1 here\nTWO\n3\n4\n5\n", None),
        (
            "install 1.0.1 here\n2\nTHREE\n4\n5\n",
            Some("install 1.0.0 here\n2\nTHREE\n4\n5\n"),
        ),
    ] {
        let tmp = install_repo();
        let dir = tmp.path();
        let path = dir.join("install.md");
        let guard = TreeGuard::take(dir);
        write_recorded(&path, "install 1.0.1 here\n2\n3\n4\n5\n").unwrap();
        std::fs::write(&path, edit).unwrap();
        let outcome = guard.put_back();
        drop(guard);
        match merged {
            Some(text) => {
                assert_eq!(read(&path), text);
                assert_eq!(outcome.merged.len(), 1, "{outcome:?}");
            }
            None => {
                assert_eq!(read(&path), edit);
                assert!(
                    outcome.left[0].1.ends_with(
                        "so it is kept as it is, still holding the run's `install 1.0.1 here`"
                    ),
                    "{outcome:?}"
                );
            }
        }
    }
}

/// The note says what a file left as it is holds: here the operator
/// removed the version line, and a binary file git cannot merge is named
/// with git's reason and the run's line it still holds.
#[test]
#[serial(tree_guard)]
fn a_file_left_as_it_is_is_named_by_what_it_holds() {
    let tmp = install_repo();
    let dir = tmp.path();
    let path = dir.join("install.md");
    std::fs::write(dir.join("bin.dat"), "head\0\ninstall 1.0.0 here\n").unwrap();
    git_test_ok(dir, &["add", "bin.dat"]);
    git_test_ok(dir, &["commit", "-q", "-m", "bin"]);
    let guard = TreeGuard::take(dir);
    write_recorded(&path, "install 1.0.1 here\n2\n3\n4\n5\n").unwrap();
    write_recorded(&dir.join("bin.dat"), "head\0\ninstall 1.0.1 here\n").unwrap();
    std::fs::write(&path, "\n2\n3\n4\n5\n").unwrap();
    std::fs::write(dir.join("bin.dat"), "head\0\ninstall 1.0.1 here\nmore\n").unwrap();
    let outcome = guard.put_back();
    drop(guard);
    let why = |f: &str| {
        let abs = std::path::absolute(dir.join(f)).unwrap();
        outcome
            .left
            .iter()
            .find(|(p, _)| *p == abs)
            .unwrap()
            .1
            .clone()
    };
    assert_eq!(
        why("install.md"),
        "changed after the run wrote it on or next to the run's own edit, so it is kept as it is; the version line is gone from it (the run wrote `install 1.0.1 here`)"
    );
    assert_eq!(
        why("bin.dat"),
        "changed after the run wrote it, so the change is kept; undoing the run's edit failed: error: Cannot merge binary files: the-file-now, still holding the run's `install 1.0.1 here`"
    );
    assert_eq!(
        read(&dir.join("bin.dat")),
        "head\0\ninstall 1.0.1 here\nmore\n"
    );
}

/// `update-index` reads a plain path, so a file whose name starts with
/// `:(literal)` keeps it in git's words.
#[test]
fn an_index_entry_named_with_the_literal_prefix_keeps_it_in_gits_words() {
    let tmp = repo();
    let err = drop_index_entry(tmp.path(), ":(literal)/../../x").unwrap_err();
    assert!(err.contains(":(literal)/../../x"), "{err}");
}

#[test]
#[serial(tree_guard)]
fn a_put_back_that_starts_after_the_exit_path_leaves_the_files_to_it() {
    let tmp = repo();
    let dir = tmp.path().to_path_buf();
    let guard = TreeGuard::take(&dir);
    write_recorded(&dir.join("a.txt"), "a1\n").unwrap();
    write_recorded(&dir.join("b.txt"), "b1\n").unwrap();
    let (writeback_done, done) = std::sync::mpsc::channel();
    let seen = dir.clone();
    let exit_path = crate::run::on_a_thread_holding_the_spawn_gate_for_good(move || {
        let dir = seen;
        // The writeback's own put-back, as the tool it waited for is ended.
        let writeback = std::thread::spawn(move || {
            let outcome = guard.put_back();
            let _ = writeback_done.send(());
            outcome
        });
        assert!(
            done.recv_timeout(std::time::Duration::from_millis(300))
                .is_err(),
            "the writeback's put-back waits for the exit path"
        );
        assert_eq!(read(&dir.join("a.txt")), "a1\n", "nothing put back yet");
        let open: Vec<_> = lock(&OPEN).iter().filter_map(Weak::upgrade).collect();
        let outcome = put_back_journal(&open[0]);
        (writeback, outcome)
    });
    let (writeback, outcome) = exit_path;
    assert_eq!(outcome.restored.len(), 2, "{outcome:?}");
    assert_eq!(read(&dir.join("a.txt")), "a0\n");
    assert_eq!(read(&dir.join("b.txt")), "b0\n");
    // The test gives the gate back, which the exit path never does.
    assert!(writeback.join().unwrap().note().is_none());
}
