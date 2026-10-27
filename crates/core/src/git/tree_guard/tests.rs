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
fn a_file_recorded_over_uncommitted_edits_is_named_and_a_clean_or_new_one_is_not() {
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
    let guard = TreeGuard::take(dir);
    for f in ["a.txt", "b.txt", "[v]/c.txt", "new.txt"] {
        write_recorded(&dir.join(f), "bumped\n").unwrap();
    }
    let paths: Vec<PathBuf> = ["a.txt", "b.txt", "[v]/c.txt", "new.txt"]
        .iter()
        .map(|f| dir.join(f))
        .collect();
    let edited = recorded_over_uncommitted_edits(&paths);
    assert_eq!(edited, vec![dir.join("a.txt"), dir.join("b.txt")]);
    drop(guard);
}

/// Writes a version writeback reaches that the guard need not put back,
/// each as (path suffix, function, reason).
const NOT_A_WRITEBACK_WRITE: &[(&str, &str, &str)] = &[(
    "cli/src/commands/changelog_sync.rs",
    "persist_update",
    "creates the parent directory of a changelog it then writes through write_recorded; a put-back removes the file, and git reports no change for the empty directory left",
)];

/// One production function for the writeback scan.
struct ScanBody {
    path: String,
    krate: String,
    /// The workspace crates its file names (`anodizer_x`).
    names_crates: std::collections::BTreeSet<String>,
    name: String,
    /// Comments and literals emptied.
    text: String,
}

/// The text between the `(` that ends at `open` and its matching `)`.
fn call_span(text: &str, open: usize) -> (usize, usize) {
    let mut depth = 0usize;
    for (i, c) in text[open..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return (open + 1, open + i);
                }
            }
            _ => {}
        }
    }
    (open + 1, text.len())
}

/// The body of a closure bound by `let <name> = |…| … { … }` in `text`,
/// from after its opening brace to its closing one.
fn local_closure_span(text: &str, name: &str) -> Option<(usize, usize)> {
    use crate::test_helpers::test_sources::cached_regex;
    let bind = cached_regex(format!(
        r"\blet\s+(?:mut\s+)?{}\s*(?::[^=]*)?=\s*(?:move\s*)?\|",
        regex::escape(name)
    ));
    let m = bind.find(text)?;
    let open = m.end() + text[m.end()..].find('{')?;
    let mut depth = 0usize;
    for (i, c) in text[open..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some((open + 1, open + i));
                }
            }
            _ => {}
        }
    }
    Some((open + 1, text.len()))
}

/// Whether the write at `at` sits in the closure of a `write_recorded_with(`
/// call and writes the path the closure is handed.
fn inside_recorded_write(text: &str, at: usize) -> bool {
    use crate::test_helpers::test_sources::cached_regex;
    let call = cached_regex(r"\bwrite_recorded_with\s*\(");
    let param = cached_regex(r"\|\s*&?([a-z_][a-z0-9_]*)\s*(?::[^|]*)?\|");
    call.find_iter(&text[..at]).any(|m| {
        let (from, to) = call_span(text, m.end() - 1);
        if !(from..to).contains(&at) {
            return false;
        }
        let Some(p) = param.captures(&text[from..to]) else {
            return false;
        };
        let arg = text[at..].split_once('(').map_or("", |(_, rest)| rest);
        let arg = arg.trim_start().trim_start_matches('&').trim_start();
        arg.strip_prefix(&p[1])
            .is_some_and(|rest| !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
    })
}

/// What the writeback scan found: each in-process write a writeback
/// reaches outside the guard (`<path> <function>`), the listed entries that
/// name no such write, the recorded writes read, and the functions read.
struct WritebackScan {
    bare: Vec<String>,
    stale: Vec<String>,
    recorded: usize,
    read: Vec<String>,
}

/// Read every closure handed to `guard_the_writeback(` and every function
/// it reaches through a call by name (a free function or a `Type::f` path
/// call, in its own crate or one its file names), and report each file
/// write ([`file_write_offsets`], a call of a [`WRITE_PRIMITIVES`] entry)
/// that is not a `write_recorded(` or the closure of a
/// `write_recorded_with(` writing the path it is handed.
///
/// [`file_write_offsets`]: crate::test_helpers::file_writes::file_write_offsets
/// [`WRITE_PRIMITIVES`]: crate::test_helpers::file_writes::WRITE_PRIMITIVES
fn writeback_scan(
    sources: &[(String, String, Vec<String>)],
    allowed: &[(&str, &str, &str)],
) -> WritebackScan {
    use crate::test_helpers::file_writes::{WRITE_PRIMITIVES, file_write_offsets};
    use crate::test_helpers::test_sources::{cached_regex, without_comments_or_literals};
    use std::collections::BTreeSet;
    const RECORDED: &[&str] = &["write_recorded", "write_recorded_with"];
    let mut bodies = Vec::new();
    for (path, whole, raw) in sources {
        let krate = path.split('/').next().unwrap_or_default().to_string();
        let names_crates: BTreeSet<String> = cached_regex(r"\banodizer_([a-z0-9_]+)")
            .captures_iter(whole)
            .map(|c| c[1].replace('_', "-"))
            .collect();
        for raw in raw {
            let text = without_comments_or_literals(raw);
            let Some(name) = cached_regex(r"\bfn\s+([A-Za-z_][A-Za-z0-9_]*)")
                .captures(&text)
                .map(|c| c[1].to_string())
            else {
                continue;
            };
            bodies.push(ScanBody {
                path: path.clone(),
                krate: krate.clone(),
                names_crates: names_crates.clone(),
                name,
                text,
            });
        }
    }
    let is_primitive = |b: &ScanBody| {
        WRITE_PRIMITIVES
            .iter()
            .any(|(suffix, _, name, _)| b.path.ends_with(suffix) && b.name == *name)
    };
    let primitive_call = cached_regex(format!(
        r"(?:^|[^.\w])({})\s*\(",
        WRITE_PRIMITIVES
            .iter()
            .map(|p| p.2)
            .filter(|n| !RECORDED.contains(n))
            .collect::<Vec<_>>()
            .join("|")
    ));
    let call = cached_regex(r"(?:^|[^.\w])([a-z_][a-z0-9_]*)\s*(?:::<[^>]*>)?\s*\(");
    let root = cached_regex(r"\bguard_the_writeback\s*\(");
    // (body, code start, code end) still to read.
    let mut queue: Vec<(usize, usize, usize)> = Vec::new();
    for (k, b) in bodies.iter().enumerate() {
        if b.name == "guard_the_writeback" {
            continue;
        }
        for m in root.find_iter(&b.text) {
            let (from, to) = call_span(&b.text, m.end() - 1);
            queue.push((k, from, to));
        }
    }
    let mut seen: BTreeSet<usize> = BTreeSet::new();
    let mut seen_closures: BTreeSet<(usize, usize)> = BTreeSet::new();
    let mut scan = WritebackScan {
        bare: Vec::new(),
        stale: Vec::new(),
        recorded: 0,
        read: Vec::new(),
    };
    let mut matched = BTreeSet::new();
    while let Some((k, from, to)) = queue.pop() {
        let b = &bodies[k];
        let code = &b.text[..to];
        scan.read.push(format!("{} {}", b.path, b.name));
        scan.recorded += RECORDED
            .iter()
            .chain(&["record_before_write"])
            .map(|r| {
                cached_regex(format!(r"\b{r}\s*\("))
                    .find_iter(&code[from..])
                    .count()
            })
            .sum::<usize>();
        let mut writes = file_write_offsets(code, from);
        writes.extend(
            primitive_call
                .captures_iter(&code[from..])
                .map(|c| from + c.get(1).map_or(0, |m| m.start())),
        );
        if writes.iter().any(|&at| !inside_recorded_write(code, at)) {
            match allowed
                .iter()
                .find(|(suffix, name, _)| b.path.ends_with(suffix) && b.name == *name)
            {
                Some(entry) => {
                    matched.insert((entry.0, entry.1));
                }
                None => scan.bare.push(format!("{} {}", b.path, b.name)),
            }
        }
        for c in call.captures_iter(&code[from..]) {
            let name = &c[1];
            // A closure bound in the same body shadows a function of its
            // name; its body is read as part of the writeback.
            if let Some(span) = local_closure_span(&b.text, name) {
                if seen_closures.insert((k, span.0)) {
                    queue.push((k, span.0, span.1));
                }
                continue;
            }
            for (j, callee) in bodies.iter().enumerate() {
                let reaches = callee.krate == b.krate || b.names_crates.contains(&callee.krate);
                let guard_own = callee.path.ends_with("core/src/git/tree_guard.rs")
                    && RECORDED.contains(&callee.name.as_str());
                if callee.name == name
                    && reaches
                    && !is_primitive(callee)
                    && !guard_own
                    && seen.insert(j)
                {
                    let start = callee.text.find('{').unwrap_or(callee.text.len());
                    queue.push((j, start, callee.text.len()));
                }
            }
        }
    }
    scan.stale = allowed
        .iter()
        .filter(|e| !matched.contains(&(e.0, e.1)))
        .map(|e| format!("{} {}", e.0, e.1))
        .collect();
    scan.read.sort();
    scan.read.dedup();
    scan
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
    let scan = writeback_scan(&sources, NOT_A_WRITEBACK_WRITE);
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
        writeback_scan(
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
    // A closure bound in the body and called from the guard is read in
    // place of a function of the same name.
    for (closure, bare) in [
        ("std::fs::write(&p, b)?;", true),
        ("git::write_recorded(&p, b)?;", false),
    ] {
        let run = format!(
            "fn run() {{ let write = |log: &L| -> Result<()> {{ {closure} Ok(()) }}; guard_the_writeback(root, || write(log))?; }}"
        );
        let scan = writeback_scan(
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
    let scan = writeback_scan(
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
    let scan = writeback_scan(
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
        ("R ", Some(Staged)),
        ("C ", Some(Staged)),
        ("MM", Some(StagedAndUnstaged)),
        ("MT", Some(StagedAndUnstaged)),
        ("MD", Some(StagedAndUnstaged)),
        ("TM", Some(StagedAndUnstaged)),
        ("TT", Some(StagedAndUnstaged)),
        ("TD", Some(StagedAndUnstaged)),
        ("RM", Some(StagedAndUnstaged)),
        ("RT", Some(StagedAndUnstaged)),
        ("RD", Some(StagedAndUnstaged)),
        ("CM", Some(StagedAndUnstaged)),
        ("CT", Some(StagedAndUnstaged)),
        ("CD", Some(StagedAndUnstaged)),
        ("DD", Some(Unmerged)),
        ("AU", Some(Unmerged)),
        ("UD", Some(Unmerged)),
        ("UA", Some(Unmerged)),
        ("DU", Some(Unmerged)),
        ("AA", Some(Unmerged)),
        ("UU", Some(Unmerged)),
        ("A ", None),
        ("AM", None),
        ("AT", None),
        ("AD", None),
        (" A", None),
        ("??", None),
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
    let index_before = git_test_stdout(dir, &["ls-files", "-s"]);
    let (result, edits) = TreeGuard::plan(dir, || -> anyhow::Result<()> {
        assert!(planning());
        for f in ["a.txt", "b.txt", "c.txt", "new.txt"] {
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
        ]
    );
    let refusal = uncommitted_edits_refusal(&edits).unwrap();
    let shown = |f: &str| crate::path_util::display_resolved(&abs(f));
    assert_eq!(
        refusal,
        format!(
            "the version writeback would write over uncommitted changes, so nothing was written: {} (unstaged), {} (staged), {} (staged and unstaged); commit or stash them, then run again",
            shown("a.txt"),
            shown("b.txt"),
            shown("c.txt")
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
