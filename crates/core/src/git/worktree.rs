//! `git worktree` wrapper for hermetic per-run workspaces.
//!
//! The determinism harness uses this to obtain a clean copy of the
//! workspace rooted at a specific commit, so `.gitignored` byproducts
//! (`target/`, `dist/`, `node_modules/`, etc.) from prior runs cannot
//! leak between builds.
//!
//! `Worktree::add` constructs the worktree (detached HEAD at the supplied
//! commit). `Drop` is best-effort: it runs `git worktree remove --force`
//! against the parent repo so the temporary tree is cleaned up even on
//! panic. Failure to remove is reported via `tracing::warn!` with the
//! captured stderr — `Drop` never panics, but silent swallowing
//! left operators with no signal when the cleanup raced an I/O error.
//! Operators can still run `git worktree prune` to reap the stale
//! administrative entry after such a leak.

use crate::run::RecordedCommand as _;
use anyhow::{Context as _, Result};
use std::path::{Path, PathBuf};

pub struct Worktree {
    repo_root: PathBuf,
    path: PathBuf,
}

impl Worktree {
    /// Create a new detached worktree at `path`, checked out at `commit`.
    ///
    /// `commit` may be any valid git revision (sha, ref name, `HEAD`).
    /// The parent repository is `repo_root`; `git -C <repo_root>
    /// worktree add --detach <path> <commit>` is invoked verbatim.
    ///
    /// On failure (path collision, locked worktree, invalid commit,
    /// dirty index) the returned error includes the captured stderr
    /// from git so the operator has an actionable detail rather than
    /// an opaque "git worktree add failed".
    ///
    /// # Errors
    ///
    /// Returns an error if `path` contains ASCII whitespace. The
    /// determinism harness composes `path` into RUSTFLAGS via
    /// `--remap-path-prefix=<path>=/anodizer`, and RUSTFLAGS is a
    /// space-delimited token list with no quoting mechanism — a path
    /// containing whitespace would be parsed as multiple arguments by
    /// rustc and either silently misremap or hard-fail the build. Reject
    /// at construction so the operator sees a clear "rename the
    /// scratch dir" message instead of an opaque rustc parse error
    /// later.
    pub fn add(repo_root: &Path, path: &Path, commit: &str) -> Result<Self> {
        if path.to_string_lossy().chars().any(char::is_whitespace) {
            anyhow::bail!(
                "git worktree path {} contains whitespace; pick a scratch directory \
                 without spaces or tabs (the determinism harness composes this path \
                 into RUSTFLAGS via `--remap-path-prefix`, which is space-delimited \
                 with no quoting support)",
                crate::path_util::display_path(path)
            );
        }
        let out = crate::git::git_command()
            .arg("-C")
            .arg(repo_root)
            .args(["worktree", "add", "--detach"])
            .arg(path)
            .arg(commit)
            .recorded_output()
            .with_context(|| {
                format!(
                    "spawn 'git worktree add' for {}",
                    crate::path_util::display_path(path)
                )
            })?;
        if !out.status.success() {
            anyhow::bail!(
                "git worktree add failed ({}) for {}: {}",
                crate::text::exit_text(out.status.code()),
                crate::path_util::display_path(path),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(Self {
            repo_root: repo_root.to_path_buf(),
            path: path.to_path_buf(),
        })
    }

    /// Absolute path to the worktree on disk.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// The names rustup reads a directory's toolchain from, in the order it
/// prefers them.
pub const TOOLCHAIN_FILE_NAMES: [&str; 2] = ["rust-toolchain", "rust-toolchain.toml"];

/// The rustup toolchain files ([`TOOLCHAIN_FILE_NAMES`]) at the root of
/// `repo_root` and in each of `dirs` (relative to it) that git does not
/// track, ignored ones included, as paths relative to `repo_root`.
///
/// A worktree holds only tracked files, so a toolchain file kept out of git
/// selects the release build's compiler in the checkout and no compiler in a
/// worktree of it.
///
/// # Errors
///
/// Returns git's error when `git ls-files` fails.
pub fn untracked_toolchain_files(repo_root: &Path, dirs: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut candidates: Vec<String> = Vec::new();
    for dir in std::iter::once(Path::new("")).chain(dirs.iter().map(PathBuf::as_path)) {
        for name in TOOLCHAIN_FILE_NAMES {
            let rel = dir.join(name).to_string_lossy().replace('\\', "/");
            let rel = rel.strip_prefix("./").unwrap_or(&rel).to_string();
            if !candidates.contains(&rel) {
                candidates.push(rel);
            }
        }
    }
    let mut args: Vec<String> = vec![
        "ls-files".into(),
        "--others".into(),
        "-z".into(),
        "--".into(),
    ];
    for rel in &candidates {
        args.push(crate::git::literal_pathspec(rel));
    }
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let listed = crate::git::git_output_in(repo_root, &arg_refs)?;
    Ok(listed
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .collect())
}

impl Drop for Worktree {
    fn drop(&mut self) {
        // Best-effort: never panic in Drop. If `git worktree remove`
        // fails (e.g. the worktree was already removed manually, or the
        // path was deleted externally), report the failure via
        // `tracing::warn!` with the captured stderr so the operator can
        // run `git worktree prune` in the parent repo to reap the
        // stale administrative entry; without the warning a leaked
        // worktree entry gives the operator no signal.
        match crate::git::git_command()
            .arg("-C")
            .arg(&self.repo_root)
            .args(["worktree", "remove", "--force"])
            .arg(&self.path)
            .recorded_output()
        {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                tracing::warn!(
                    "git worktree remove '{}' failed during Drop ({}: {}); \
                     run `git worktree prune` in the parent repo to reap the stale entry",
                    self.path.display(),
                    crate::text::exit_text(out.status.code()),
                    String::from_utf8_lossy(&out.stderr).trim(),
                );
            }
            Err(err) => {
                tracing::warn!(
                    "failed to spawn 'git worktree remove' for '{}' during Drop ({err}); \
                     run `git worktree prune` in the parent repo to reap the stale entry",
                    self.path.display(),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use tempfile::TempDir;

    fn init_repo() -> TempDir {
        let dir = tempfile::tempdir().unwrap();
        anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.arg("-C").arg(dir.path()).arg("init");
                cmd
            },
            "git",
        );
        anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.arg("-C")
                    .arg(dir.path())
                    .args(["config", "user.email", "test@example.com"]);
                cmd
            },
            "git",
        );
        anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.arg("-C")
                    .arg(dir.path())
                    .args(["config", "user.name", "test"]);
                cmd
            },
            "git",
        );
        std::fs::write(dir.path().join("a.txt"), "hello").unwrap();
        anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.arg("-C").arg(dir.path()).args(["add", "a.txt"]);
                cmd
            },
            "git",
        );
        anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.arg("-C").arg(dir.path()).args(["commit", "-m", "init"]);
                cmd
            },
            "git",
        );
        dir
    }

    fn git(dir: &Path, args: &[&str]) {
        anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.arg("-C").arg(dir).args(args);
                cmd
            },
            "git",
        );
    }

    #[test]
    fn untracked_and_ignored_toolchain_files_are_listed_and_tracked_ones_are_not() {
        let repo = init_repo();
        let root = repo.path();
        for dir in ["crates/a", "crates/b", "crates/c"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("crates/b/rust-toolchain.toml"), "tracked").unwrap();
        git(root, &["add", "crates/b/rust-toolchain.toml"]);
        git(root, &["commit", "-m", "tracked toolchain"]);
        std::fs::write(root.join(".gitignore"), "rust-toolchain.toml\n").unwrap();
        std::fs::write(root.join("rust-toolchain.toml"), "ignored").unwrap();
        std::fs::write(root.join("crates/a/rust-toolchain"), "untracked").unwrap();
        // A toolchain file in a directory that is not a crate's is not asked for.
        std::fs::write(root.join("crates/c/rust-toolchain.toml"), "elsewhere").unwrap();

        let mut found = untracked_toolchain_files(
            root,
            &[
                PathBuf::from("crates/a"),
                PathBuf::from("crates/b"),
                PathBuf::from("."),
            ],
        )
        .unwrap();
        found.sort();
        assert_eq!(
            found,
            vec![
                PathBuf::from("crates/a/rust-toolchain"),
                PathBuf::from("rust-toolchain.toml"),
            ]
        );
    }

    #[test]
    fn worktree_add_creates_directory_at_given_path() {
        let repo = init_repo();
        let wt_dir = tempfile::tempdir().unwrap();
        let wt = Worktree::add(repo.path(), &wt_dir.path().join("wt1"), "HEAD").unwrap();
        assert!(wt.path().exists());
        assert!(wt.path().join("a.txt").exists());
    }

    #[test]
    fn worktree_drop_removes_directory_and_prunes() {
        let repo = init_repo();
        let wt_dir = tempfile::tempdir().unwrap();
        let path: PathBuf;
        {
            let wt = Worktree::add(repo.path(), &wt_dir.path().join("wt2"), "HEAD").unwrap();
            path = wt.path().to_path_buf();
            assert!(path.exists());
        } // dropped here
        // After drop, the path should be gone.
        assert!(!path.exists(), "worktree path persisted after Drop");
    }

    #[test]
    fn worktree_add_for_explicit_commit_checks_out_that_commit() {
        let repo = init_repo();
        // Get HEAD commit hash
        let out = anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.arg("-C").arg(repo.path()).args(["rev-parse", "HEAD"]);
                cmd
            },
            "git",
        );
        let head_hash = String::from_utf8(out.stdout).unwrap().trim().to_string();
        let wt_dir = tempfile::tempdir().unwrap();
        let wt = Worktree::add(repo.path(), &wt_dir.path().join("wt3"), &head_hash).unwrap();
        // Verify the worktree's HEAD matches.
        let out = anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.arg("-C").arg(wt.path()).args(["rev-parse", "HEAD"]);
                cmd
            },
            "git",
        );
        let wt_head = String::from_utf8(out.stdout).unwrap().trim().to_string();
        assert_eq!(wt_head, head_hash);
    }

    #[test]
    fn worktree_concurrent_adds_do_not_collide() {
        let repo = init_repo();
        let wt_dir = tempfile::tempdir().unwrap();
        let wt1 = Worktree::add(repo.path(), &wt_dir.path().join("wt-a"), "HEAD").unwrap();
        let wt2 = Worktree::add(repo.path(), &wt_dir.path().join("wt-b"), "HEAD").unwrap();
        assert_ne!(wt1.path(), wt2.path());
        assert!(wt1.path().exists());
        assert!(wt2.path().exists());
    }

    #[test]
    fn worktree_add_reports_stderr_on_failure() {
        // Invalid commit-ish: git emits a `fatal:` stderr line. The
        // returned error must carry that detail through, not the
        // previous opaque "git worktree add failed" string.
        let repo = init_repo();
        let wt_dir = tempfile::tempdir().unwrap();
        let result = Worktree::add(
            repo.path(),
            &wt_dir.path().join("wt-bad"),
            "this-ref-does-not-exist-anywhere",
        );
        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("invalid commit must error"),
        };
        let msg = err.to_string();
        assert!(
            msg.contains("fatal:")
                || msg.contains("invalid reference")
                || msg.contains("not a valid"),
            "error must include captured git stderr; got: {msg}",
        );
        assert!(
            msg.contains("git worktree add failed"),
            "error must still identify the failing operation; got: {msg}",
        );
    }

    #[test]
    fn worktree_add_rejects_whitespace_in_path() {
        // Whitespace in the worktree path breaks RUSTFLAGS injection
        // downstream (--remap-path-prefix=<path>=...), so Worktree::add
        // must reject the path before git ever runs.
        let repo = init_repo();
        let wt_dir = tempfile::tempdir().unwrap();
        let bad_path = wt_dir.path().join("wt with spaces");
        let err = match Worktree::add(repo.path(), &bad_path, "HEAD") {
            Err(e) => e,
            Ok(_) => panic!("whitespace path must be rejected"),
        };
        let msg = err.to_string();
        assert!(
            msg.contains("whitespace"),
            "error must explain the whitespace constraint; got: {msg}"
        );
        assert!(
            msg.contains("RUSTFLAGS"),
            "error must point at the downstream RUSTFLAGS reason; got: {msg}"
        );
    }

    #[test]
    fn worktree_drop_does_not_panic_when_path_already_removed() {
        // Simulate an external actor (operator, racing CI cleanup)
        // removing the worktree directory underneath. Drop must
        // not panic; the failure is reported via tracing::warn! which
        // the test harness does not assert on directly, so the only
        // assertion is the absence of a panic.
        let repo = init_repo();
        let wt_dir = tempfile::tempdir().unwrap();
        let wt = Worktree::add(repo.path(), &wt_dir.path().join("wt-vanish"), "HEAD").unwrap();
        let path = wt.path().to_path_buf();
        std::fs::remove_dir_all(&path).expect("manual remove should succeed");
        assert!(!path.exists());
        // Drop here — must not panic even though the path is gone.
        drop(wt);
    }
}
