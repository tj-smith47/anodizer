//! Shared `git revert <commit> --no-edit` + `git push` helper used by every
//! git-revert publisher (homebrew / scoop / nix / aur) whose rollback
//! shape is "create a revert commit on the publisher-owned repo, push
//! it to the same branch".
//!
//! The commit reverted is the one the publish pushed, recorded in the
//! evidence at push time. Reverting `HEAD` instead undid whatever was
//! newest on the branch at rollback time: another release's commit, or a
//! revert already made, which re-applied the withdrawn release.
//!
//! Why re-clone instead of reuse a `target/anodizer/<publisher>/` clone?
//! All four git-revert publishers clone into a `tempfile::tempdir()` that
//! is dropped at the end of `publish_to_X`. Persisting the clone would
//! change the publish path's working-tree footprint (each publisher's
//! `publish_to_X` body intentionally leaves no on-disk state) and would
//! leak secrets onto disk for longer than necessary. Recording
//! `{repo_url, branch, commit, ssh hints}` in
//! [`anodizer_core::PublishEvidence::extra`] and re-cloning at rollback
//! time keeps the publish path intact and trades one extra `git clone`
//! (rare, only on rollback) for less risk of touching unrelated state.
//!
//! The helper itself shells out to real `git` via
//! [`std::process::Command`]. The tests use a tempdir-backed real repo
//! with a bare remote so the helper exercises the same code path it
//! will hit in production.

use anodizer_core::run::RecordedCommand as _;
use anyhow::{Context as _, Result};
use std::path::Path;
use std::time::{Duration, Instant};

use super::clone::{clone_repo_ssh, clone_repo_with_auth};
use super::cmd::{PushLadder, run_git_in, run_git_in_timeout, run_git_push_retrying};
use anodizer_core::git::GIT_REMOTE_READ_TIMEOUT;
use anodizer_core::log::StageLogger;
use anodizer_core::retry::RetryPolicy;

/// Wall-clock bound on the rollback `git push` of a revert commit. The push hits
/// the publisher remote, so a wedged connection must not hang the rollback
/// forever; on expiry the subtree is killed and the failure is reported. Sized as a
/// remote push.
const GIT_REVERT_PUSH_TIMEOUT: Duration = Duration::from_secs(600);

/// Description of a publisher-owned repo whose pushed commit should be
/// reverted + pushed.
///
/// This is the structured form of what gets serialized into
/// `PublishEvidence.extra` and decoded back at rollback time. Each
/// git-revert publisher records one of these per target it pushed to.
///
/// `target` identifies the artifact within the publisher (formula
/// name, manifest name, AUR package name, ...) so rollback warnings
/// can include it. The remaining fields describe how to re-clone.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RevertTarget {
    /// Per-publisher human label for the target — typically the
    /// crate name, formula name, or cask name. Appears in log lines.
    pub target: String,
    /// HTTPS clone URL (`https://github.com/owner/name.git`) OR a non-
    /// HTTPS git URL (AUR: `ssh://aur@aur.archlinux.org/<pkg>.git`).
    pub repo_url: String,
    /// Branch to push back to. `None` means "use the cloned default
    /// branch" — `clone --depth=1` puts HEAD on the default branch,
    /// so the helper falls back to `HEAD` in the push refspec.
    pub branch: Option<String>,
    /// The commit the publish pushed, as recorded at push time. `None`
    /// is a record written before the commit was recorded: nothing can
    /// be reverted safely from it, and the target is skipped with a
    /// warning.
    pub commit: Option<String>,
    /// Auth token (used only when `repo_url` is HTTPS). Captured at
    /// run-time from the same env-var resolver `clone_repo` uses so
    /// rollback works without re-resolving config. `None` means use
    /// the system's git credential helper / unauthenticated clone.
    ///
    /// SECURITY: the token never ends up in `PublishEvidence.extra` —
    /// rollback resolves it from the env at rollback time via
    /// [`crate::util::resolve_repo_token`]. This struct's `token`
    /// field is populated only in the in-process call shape passed
    /// directly to [`run_git_revert_and_push`]; it is NOT serialized.
    pub token: Option<String>,
    /// SSH private-key material (only when `repo_url` is non-HTTPS).
    /// Same secret-safety contract as `token` above — never
    /// serialized into evidence; resolved at rollback time from the
    /// caller-provided source.
    pub private_key: Option<String>,
    /// Custom `GIT_SSH_COMMAND` override; mirrors the publish path's
    /// SSH plumbing in [`crate::util::clone_repo_ssh`].
    pub ssh_command: Option<String>,
}

anodizer_core::debug_redacted!(RevertTarget { target, repo_url, branch, commit, ssh_command } redact { token, private_key });

/// What one target's revert did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RevertOutcome {
    /// A revert commit for the recorded commit was pushed.
    Reverted,
    /// Nothing was pushed because the commit is already undone, for the
    /// reason given: it is not in the repository or not on the branch
    /// (force-pushed away, or the branch deleted), or a revert of it is
    /// already on the branch. A rollback run again converges here.
    AlreadyUndone(String),
    /// Nothing was pushed because the record names no pushed commit (it was
    /// written by an earlier anodizer), so no rollback can tell which commit
    /// to revert.
    Unrecorded(String),
}

/// Re-clone the publisher-owned repo, create a `git revert <commit>
/// --no-edit` commit on top of the branch, and push it.
///
/// Failure modes (any one is a hard error from this helper — callers
/// catch + warn so other targets still get tried):
///
/// 1. Clone or fetch fails (network, auth, repo gone).
/// 2. `git revert <commit> --no-edit` fails (conflict with a later commit).
/// 3. `git push` fails (branch protection, race, auth revoked).
///
/// A target whose commit is already undone is [`RevertOutcome::AlreadyUndone`]
/// and one whose record names no commit is [`RevertOutcome::Unrecorded`],
/// never an error.
pub(crate) fn run_git_revert_and_push(
    target: &RevertTarget,
    source_root: &Path,
    retry: &RetryPolicy,
    deadline: Option<Instant>,
    log: &StageLogger,
) -> Result<RevertOutcome> {
    let Some(commit) = target.commit.as_deref() else {
        return Ok(RevertOutcome::Unrecorded(
            "the record names no pushed commit (written by an earlier anodizer); nothing reverted"
                .into(),
        ));
    };
    let tmp_dir = tempfile::tempdir().context("git_revert: create temp dir")?;
    let repo_path = tmp_dir.path();

    // Re-clone using the same shape as the publish path: SSH when an
    // SSH URL or private-key is present, HTTPS-with-token otherwise.
    // This keeps the rollback code path on the same authentication
    // contract the publish path validated at run-time.
    let is_ssh = !target.repo_url.starts_with("https://")
        || target.private_key.is_some()
        || target.ssh_command.is_some();
    if is_ssh {
        clone_repo_ssh(
            &target.repo_url,
            target.private_key.as_deref(),
            target.ssh_command.as_deref(),
            repo_path,
            "git_revert",
            log,
        )?;
    } else {
        clone_repo_with_auth(
            &target.repo_url,
            target.token.as_deref(),
            repo_path,
            "git_revert",
            log,
        )?;
    }
    check_out_branch_with_history(repo_path, target.branch.as_deref(), log)?;

    let branch_label = target.branch.as_deref().unwrap_or("the default branch");
    if !git_succeeds(
        repo_path,
        &["cat-file", "-e", &format!("{commit}^{{commit}}")],
    )? {
        return Ok(RevertOutcome::AlreadyUndone(format!(
            "commit {commit} is not in the repository; nothing reverted"
        )));
    }
    if !git_succeeds(repo_path, &["merge-base", "--is-ancestor", commit, "HEAD"])? {
        return Ok(RevertOutcome::AlreadyUndone(format!(
            "commit {commit} is not on {branch_label}; nothing reverted"
        )));
    }
    if let Some(by) = existing_revert_of(repo_path, commit)? {
        return Ok(RevertOutcome::AlreadyUndone(format!(
            "commit {commit} was already reverted by {by}; nothing reverted"
        )));
    }

    revert_commit_in(repo_path, commit, source_root)?;
    push_after_revert(repo_path, target.branch.as_deref(), retry, deadline, log)?;
    Ok(RevertOutcome::Reverted)
}

/// Put the clone on `branch` with enough history to find the recorded
/// commit. The publish path clones `--depth=1`, so the history is fetched
/// whole; `branch` is fetched and checked out when it is not the default.
fn check_out_branch_with_history(
    repo_path: &Path,
    branch: Option<&str>,
    log: &StageLogger,
) -> Result<()> {
    if git_stdout(repo_path, &["rev-parse", "--is-shallow-repository"])?.trim() == "true" {
        run_git_in_timeout(
            repo_path,
            &["fetch", "--unshallow", "origin"],
            "git_revert: git fetch --unshallow",
            None,
            log,
            GIT_REMOTE_READ_TIMEOUT,
        )?;
    }
    if let Some(branch) = branch {
        let refspec = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
        run_git_in_timeout(
            repo_path,
            &["fetch", "origin", &refspec],
            &format!("git_revert: git fetch origin {branch}"),
            None,
            log,
            GIT_REMOTE_READ_TIMEOUT,
        )?;
        run_git_in(
            repo_path,
            &[
                "checkout",
                "-B",
                branch,
                &format!("refs/remotes/origin/{branch}"),
            ],
            &format!("git_revert: git checkout -B {branch}"),
        )?;
    }
    Ok(())
}

/// The hash of a commit after `commit` on the current branch whose body
/// says it reverts it, if there is one. `git revert` writes
/// `This reverts commit <full hash>.` into every revert it creates.
fn existing_revert_of(repo_path: &Path, commit: &str) -> Result<Option<String>> {
    let full = git_stdout(
        repo_path,
        &["rev-parse", "--verify", &format!("{commit}^{{commit}}")],
    )?;
    let out = git_stdout(
        repo_path,
        &[
            "log",
            "--format=%H",
            "-F",
            &format!("--grep=This reverts commit {}", full.trim()),
            &format!("{commit}..HEAD"),
        ],
    )?;
    Ok(out.lines().next().map(str::to_string))
}

fn git_succeeds(repo_path: &Path, args: &[&str]) -> Result<bool> {
    let status = anodizer_core::git::git_command()
        .args(args)
        .current_dir(repo_path)
        .recorded_output()
        .with_context(|| {
            format!(
                "git_revert: git {} in {}",
                anodizer_core::git::shown_git_args(args),
                anodizer_core::path_util::display_path(repo_path)
            )
        })?;
    Ok(status.status.success())
}

fn git_stdout(repo_path: &Path, args: &[&str]) -> Result<String> {
    let output = anodizer_core::git::git_command()
        .args(args)
        .current_dir(repo_path)
        .recorded_output()
        .with_context(|| {
            format!(
                "git_revert: git {} in {}",
                anodizer_core::git::shown_git_args(args),
                anodizer_core::path_util::display_path(repo_path)
            )
        })?;
    if !output.status.success() {
        anyhow::bail!(
            "git_revert: git {} failed in {} ({})\nstderr: {}",
            anodizer_core::git::shown_git_args(args),
            anodizer_core::path_util::display_path(repo_path),
            anodizer_core::text::exit_text(output.status.code()),
            anodizer_core::git::shown_git_text(&String::from_utf8_lossy(&output.stderr), args),
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Run `git revert <commit> --no-edit` inside `path`. Captures stderr on
/// failure so a conflict failure mode is visible, and aborts the revert so
/// the clone is not left mid-operation.
///
/// `--no-edit` keeps the revert non-interactive (no $EDITOR invocation
/// in CI / non-tty environments). The revert commit carries an explicit
/// identity via `GIT_AUTHOR_*`/`GIT_COMMITTER_*` env vars (same mechanism
/// and same resolved name/email as the forward publish commit, via
/// [`super::commit::resolved_commit_identity`]) because self-hosted
/// runners without a global `~/.gitconfig` have no ambient identity for
/// `git revert` to fall back on, and would otherwise fail every rollback
/// with "Author identity unknown" (exit 128).
fn revert_commit_in(path: &Path, commit: &str, source_root: &Path) -> Result<()> {
    // Reject a dirty working tree up front. `git revert` would otherwise
    // either succeed against a clean tree or fail with a less actionable
    // "your local changes would be overwritten" message. The dirty-tree
    // condition is reported explicitly so the warn line a caller logs
    // points at the right cause.
    let status = anodizer_core::git::git_command()
        .args(["status", "--porcelain"])
        .current_dir(path)
        .recorded_output()
        .with_context(|| {
            format!(
                "git_revert: git status in {}",
                anodizer_core::path_util::display_path(path)
            )
        })?;
    if !status.status.success() {
        anyhow::bail!(
            "git_revert: git status failed in {} ({})\nstderr: {}",
            anodizer_core::path_util::display_path(path),
            anodizer_core::text::exit_text(status.status.code()),
            String::from_utf8_lossy(&status.stderr),
        );
    }
    if !status.stdout.is_empty() {
        anyhow::bail!(
            "git_revert: refusing to revert in a dirty working tree at {}\nstatus:\n{}",
            anodizer_core::path_util::display_path(path),
            String::from_utf8_lossy(&status.stdout),
        );
    }

    let (author_name, author_email) = super::commit::resolved_commit_identity(source_root);
    let output = anodizer_core::git::git_command()
        .args(["revert", commit, "--no-edit"])
        .current_dir(path)
        .env("GIT_AUTHOR_NAME", &author_name)
        .env("GIT_AUTHOR_EMAIL", &author_email)
        .env("GIT_COMMITTER_NAME", &author_name)
        .env("GIT_COMMITTER_EMAIL", &author_email)
        .recorded_output()
        .with_context(|| {
            format!(
                "git_revert: git revert in {}",
                anodizer_core::path_util::display_path(path)
            )
        })?;
    if !output.status.success() {
        // Best effort: a conflicted revert leaves the clone mid-revert, and
        // the temp dir is removed anyway.
        let _ = anodizer_core::git::git_command()
            .args(["revert", "--abort"])
            .current_dir(path)
            .recorded_output();
        anyhow::bail!(
            "git_revert: git revert {commit} failed in {} ({})\nstderr: {}",
            anodizer_core::path_util::display_path(path),
            anodizer_core::text::exit_text(output.status.code()),
            anodizer_core::git::shown_git_text(
                &String::from_utf8_lossy(&output.stderr),
                &["revert", commit, "--no-edit"]
            ),
        );
    }
    Ok(())
}

/// Push the revert commit back to the publisher-owned remote.
///
/// `branch = Some("master")` pushes to `origin master`. `branch = None`
/// pushes `HEAD` to its current upstream — same shape `commit_and_push_
/// with_opts` uses for publishers that don't pin a branch.
fn push_after_revert(
    path: &Path,
    branch: Option<&str>,
    retry: &RetryPolicy,
    deadline: Option<Instant>,
    log: &StageLogger,
) -> Result<()> {
    let args: Vec<&str> = match branch {
        Some(b) => vec!["push", "origin", b],
        None => vec!["push", "origin", "HEAD"],
    };
    // Bounded and retried on the same terms as the forward publish push: a
    // rollback that gives up on one dropped connection leaves the publisher
    // holding the version it was asked to withdraw, which is the failure mode
    // rollback exists to prevent.
    run_git_push_retrying(
        path,
        &args,
        "git_revert: git push",
        None,
        log,
        GIT_REVERT_PUSH_TIMEOUT,
        PushLadder {
            policy: retry,
            deadline,
        },
    )
    .with_context(|| {
        format!(
            "git_revert: git push in {}",
            anodizer_core::path_util::display_path(path)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use anodizer_core::log::{StageLogger, Verbosity};
    use anodizer_core::test_helpers::env::EnvGuard;

    /// Single-attempt ladder: these tests drive local bare remotes whose
    /// failures are deterministic, so a retry would only add wall-clock.
    const TEST_PUSH_RETRY: RetryPolicy = RetryPolicy {
        max_attempts: 1,
        base_delay: Duration::from_millis(0),
        max_delay: Duration::from_millis(0),
    };
    use serial_test::serial;
    use std::process::Command;

    /// Build a bare remote + a working clone with one commit on `master`.
    /// Returns `(bare_remote_url, _tmp_holder_for_lifetime)`.
    fn init_bare_remote_with_one_commit() -> (String, tempfile::TempDir, tempfile::TempDir) {
        let bare = tempfile::tempdir().expect("bare tempdir");
        let work = tempfile::tempdir().expect("work tempdir");

        // Init the bare remote.
        let ok = anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.args(["init", "--bare", "-b", "master"])
                    .arg(bare.path());
                cmd
            },
            "git",
        )
        .status
        .success();
        assert!(ok, "git init --bare failed");

        // Init the working clone, commit a file, push to the bare remote.
        for args in [
            vec!["init", "-b", "master"],
            vec!["config", "user.email", "test@example.invalid"],
            vec!["config", "user.name", "Test"],
        ] {
            anodizer_core::test_helpers::git_test_ok(work.path(), &args);
        }
        std::fs::write(work.path().join("README"), "hello\n").unwrap();
        for args in [
            vec!["add", "README"],
            vec!["commit", "-m", "initial commit"],
        ] {
            anodizer_core::test_helpers::git_test_ok(work.path(), &args);
        }
        // `git remote add origin <path>` takes a filesystem path argument
        // which OsStr-based Command::arg handles directly; keep it out of
        // the &str-loop above.
        assert!(
            anodizer_core::test_helpers::output_with_spawn_retry(
                || {
                    let mut cmd = Command::new("git");
                    cmd.args(["remote", "add", "origin"])
                        .arg(bare.path())
                        .current_dir(work.path());
                    cmd
                },
                "git",
            )
            .status
            .success(),
            "git remote add origin failed"
        );
        assert!(
            anodizer_core::test_helpers::output_with_spawn_retry(
                || {
                    let mut cmd = Command::new("git");
                    cmd.args(["push", "-u", "origin", "master"])
                        .current_dir(work.path());
                    cmd
                },
                "git",
            )
            .status
            .success()
        );

        let url = bare.path().to_string_lossy().into_owned();
        (url, bare, work)
    }

    fn head_of(repo: &Path) -> String {
        git_stdout(repo, &["rev-parse", "HEAD"])
            .expect("rev-parse")
            .trim()
            .to_string()
    }

    fn commit_file(repo: &Path, name: &str, body: &str, subject: &str) -> String {
        std::fs::write(repo.join(name), body).unwrap();
        for args in [vec!["add", name], vec!["commit", "-m", subject]] {
            anodizer_core::test_helpers::git_test_ok(repo, &args);
        }
        anodizer_core::test_helpers::git_test_ok(repo, &["push", "origin", "master"]);
        head_of(repo)
    }

    fn target_for(url: &str, commit: Option<&str>) -> RevertTarget {
        RevertTarget {
            target: "demo".into(),
            repo_url: url.into(),
            branch: Some("master".into()),
            commit: commit.map(str::to_string),
            token: None,
            private_key: None,
            ssh_command: None,
        }
    }

    fn subjects(url: &str) -> Vec<String> {
        let verify_dir = tempfile::tempdir().expect("verify tempdir");
        assert!(
            anodizer_core::test_helpers::output_with_spawn_retry(
                || {
                    let mut cmd = Command::new("git");
                    cmd.args(["clone", url]).arg(verify_dir.path().join("repo"));
                    cmd
                },
                "git",
            )
            .status
            .success()
        );
        git_stdout(&verify_dir.path().join("repo"), &["log", "--pretty=%s"])
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn git_revert_and_push_creates_revert_commit_on_clean_repo() {
        let (url, _bare, work) = init_bare_remote_with_one_commit();
        let log = StageLogger::new("test", Verbosity::Normal);
        let target = target_for(&url, Some(&head_of(work.path())));
        // The helper re-clones, reverts the recorded commit, pushes back to
        // the bare remote. A fresh clone must then have HEAD as a revert
        // commit (subject starts with `Revert`).
        let outcome =
            run_git_revert_and_push(&target, Path::new("."), &TEST_PUSH_RETRY, None, &log)
                .expect("revert+push ok");
        assert_eq!(outcome, RevertOutcome::Reverted);

        let verify_dir = tempfile::tempdir().expect("verify tempdir");
        let ok = anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.args(["clone", "--depth=2", &url])
                    .arg(verify_dir.path().join("repo"));
                cmd
            },
            "git",
        )
        .status
        .success();
        assert!(ok, "git clone for verification failed");
        let log_out = anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.args(["log", "-1", "--pretty=%s"])
                    .current_dir(verify_dir.path().join("repo"));
                cmd
            },
            "git",
        );
        let subject = String::from_utf8_lossy(&log_out.stdout).trim().to_string();
        assert!(
            subject.starts_with("Revert"),
            "expected HEAD to be a revert commit, got subject={subject:?}"
        );
    }

    /// The revert undoes the recorded commit and nothing newer: a commit
    /// pushed after the release stays, and the release's own commit is the
    /// one reverted. Reverting `HEAD` would have undone the newer commit.
    #[test]
    fn the_recorded_commit_is_reverted_not_the_branch_head() {
        let (url, _bare, work) = init_bare_remote_with_one_commit();
        let log = StageLogger::new("test", Verbosity::Normal);
        let released = commit_file(work.path(), "formula.rb", "v1\n", "release 1.0.0");
        let later = commit_file(work.path(), "other.rb", "x\n", "unrelated later change");
        let target = target_for(&url, Some(&released));
        let outcome =
            run_git_revert_and_push(&target, Path::new("."), &TEST_PUSH_RETRY, None, &log).unwrap();
        assert_eq!(outcome, RevertOutcome::Reverted);
        let subjects = subjects(&url);
        assert_eq!(subjects[0], "Revert \"release 1.0.0\"");
        assert_eq!(subjects[1], "unrelated later change");
        assert_eq!(head_of(work.path()), later, "the later commit is untouched");
    }

    /// A record with no commit, a commit the branch no longer holds, and a
    /// commit already reverted are each skipped with a reason, and the
    /// remote is left as it was.
    #[test]
    fn a_commit_that_cannot_be_reverted_safely_is_skipped() {
        let (url, _bare, work) = init_bare_remote_with_one_commit();
        let log = StageLogger::new("test", Verbosity::Normal);
        let released = commit_file(work.path(), "formula.rb", "v1\n", "release 1.0.0");
        let before = subjects(&url);

        let none = run_git_revert_and_push(
            &target_for(&url, None),
            Path::new("."),
            &TEST_PUSH_RETRY,
            None,
            &log,
        )
        .unwrap();
        assert!(
            matches!(&none, RevertOutcome::Unrecorded(why) if why.contains("names no pushed commit")),
            "{none:?}"
        );

        let gone = "0123456789abcdef0123456789abcdef01234567";
        let absent = run_git_revert_and_push(
            &target_for(&url, Some(gone)),
            Path::new("."),
            &TEST_PUSH_RETRY,
            None,
            &log,
        )
        .unwrap();
        assert!(
            matches!(&absent, RevertOutcome::AlreadyUndone(why) if why.contains("is not in the repository")),
            "{absent:?}"
        );
        assert_eq!(subjects(&url), before, "a skip pushes nothing");

        let first = run_git_revert_and_push(
            &target_for(&url, Some(&released)),
            Path::new("."),
            &TEST_PUSH_RETRY,
            None,
            &log,
        )
        .unwrap();
        assert_eq!(first, RevertOutcome::Reverted);
        let again = run_git_revert_and_push(
            &target_for(&url, Some(&released)),
            Path::new("."),
            &TEST_PUSH_RETRY,
            None,
            &log,
        )
        .unwrap();
        assert!(
            matches!(&again, RevertOutcome::AlreadyUndone(why) if why.contains("was already reverted by")),
            "{again:?}"
        );
        assert_eq!(subjects(&url).len(), before.len() + 1, "reverted once");
    }

    /// A commit on another branch of the same repository is not on the
    /// recorded branch, so it is skipped rather than reverted onto it.
    #[test]
    fn a_commit_on_another_branch_is_skipped() {
        let (url, _bare, work) = init_bare_remote_with_one_commit();
        let log = StageLogger::new("test", Verbosity::Normal);
        anodizer_core::test_helpers::git_test_ok(work.path(), &["checkout", "-b", "side"]);
        std::fs::write(work.path().join("side.rb"), "s\n").unwrap();
        for args in [
            vec!["add", "side.rb"],
            vec!["commit", "-m", "side commit"],
            vec!["push", "origin", "side"],
        ] {
            anodizer_core::test_helpers::git_test_ok(work.path(), &args);
        }
        let side = head_of(work.path());
        let outcome = run_git_revert_and_push(
            &target_for(&url, Some(&side)),
            Path::new("."),
            &TEST_PUSH_RETRY,
            None,
            &log,
        )
        .unwrap();
        assert!(
            matches!(&outcome, RevertOutcome::AlreadyUndone(why) if why.contains("is not on master")),
            "{outcome:?}"
        );
    }

    #[test]
    fn git_revert_and_push_fails_loudly_on_dirty_tree() {
        // Stand up a real repo, add a stray unstaged file, then call
        // `revert_commit_in` directly: it must refuse and bail.
        let (_url, _bare, work) = init_bare_remote_with_one_commit();
        std::fs::write(work.path().join("stray"), "dirty\n").unwrap();
        let err = revert_commit_in(work.path(), "HEAD", Path::new("."))
            .expect_err("dirty tree should fail before revert runs");
        let msg = format!("{err:?}");
        assert!(
            msg.contains("dirty working tree"),
            "expected dirty-tree error, got: {msg}"
        );
    }

    /// Regression for the runner failure mode: on a host with no ambient git
    /// identity anywhere in the resolution chain (`GIT_AUTHOR_*`/
    /// `GIT_COMMITTER_*` env unset, no global config, no system config, and a
    /// fresh clone has no local `user.*` either), `git revert` used to fail
    /// with "Author identity unknown" because `revert_commit_in` set no
    /// identity on the child. It now applies the same resolved identity the
    /// forward publish commit uses. This test does NOT use
    /// `init_bare_remote_with_one_commit()` — its fixture commits would
    /// otherwise be indistinguishable from the identity resolution under
    /// test; the guards below strip every ambient `GIT_*` identity source
    /// so only `revert_commit_in`'s own resolution can supply one.
    #[test]
    #[serial(git_env)]
    fn revert_commit_in_succeeds_with_no_ambient_identity() {
        let bare = tempfile::tempdir().expect("bare tempdir");
        let work = tempfile::tempdir().expect("work tempdir");

        // Neutralize the ambient git config for the WHOLE test, before the
        // first git command runs, so the clone's checkout obeys it too: on a
        // host whose system gitconfig enables `core.autocrlf` (git-for-Windows)
        // a clone under the real config would check `README` out as CRLF, and
        // the later autocrlf-off neutralization would make `revert_commit_in`'s
        // dirty-tree guard compare that CRLF tree against the LF blob and
        // fabricate a phantom `M README`. With one config in effect throughout
        // (autocrlf off), the checkout stays LF, the tree is clean, and the
        // revert proceeds. This also strips ambient GIT_AUTHOR_*/GIT_COMMITTER_*
        // and points global/system config at nothing so no host
        // ~/.gitconfig / /etc/gitconfig identity can leak in and mask the bug.
        let _author_name = EnvGuard::remove("GIT_AUTHOR_NAME");
        let _author_email = EnvGuard::remove("GIT_AUTHOR_EMAIL");
        let _committer_name = EnvGuard::remove("GIT_COMMITTER_NAME");
        let _committer_email = EnvGuard::remove("GIT_COMMITTER_EMAIL");
        let _config_global = EnvGuard::set("GIT_CONFIG_GLOBAL", "/dev/null");
        let _config_nosystem = EnvGuard::set("GIT_CONFIG_NOSYSTEM", "1");

        assert!(
            anodizer_core::test_helpers::output_with_spawn_retry(
                || {
                    let mut cmd = Command::new("git");
                    cmd.args(["init", "--bare", "-b", "master"])
                        .arg(bare.path());
                    cmd
                },
                "git",
            )
            .status
            .success()
        );
        for args in [
            vec!["init", "-b", "master"],
            vec!["config", "user.email", "seed@example.invalid"],
            vec!["config", "user.name", "Seed"],
        ] {
            assert!(
                anodizer_core::test_helpers::output_with_spawn_retry(
                    || {
                        let mut cmd = Command::new("git");
                        cmd.args(&args).current_dir(work.path());
                        cmd
                    },
                    "git",
                )
                .status
                .success(),
                "git {args:?} failed"
            );
        }
        std::fs::write(work.path().join("README"), "hello\n").unwrap();
        assert!(
            anodizer_core::test_helpers::output_with_spawn_retry(
                || {
                    let mut cmd = Command::new("git");
                    cmd.args(["add", "README"]).current_dir(work.path());
                    cmd
                },
                "git",
            )
            .status
            .success()
        );
        assert!(
            anodizer_core::test_helpers::output_with_spawn_retry(
                || {
                    let mut cmd = Command::new("git");
                    cmd.args(["commit", "-m", "initial commit"])
                        .current_dir(work.path());
                    cmd
                },
                "git",
            )
            .status
            .success()
        );
        assert!(
            anodizer_core::test_helpers::output_with_spawn_retry(
                || {
                    let mut cmd = Command::new("git");
                    cmd.args(["remote", "add", "origin"])
                        .arg(bare.path())
                        .current_dir(work.path());
                    cmd
                },
                "git",
            )
            .status
            .success()
        );
        assert!(
            anodizer_core::test_helpers::output_with_spawn_retry(
                || {
                    let mut cmd = Command::new("git");
                    cmd.args(["push", "-u", "origin", "master"])
                        .current_dir(work.path());
                    cmd
                },
                "git",
            )
            .status
            .success()
        );

        // A fresh clone carries no local `user.*` config of its own.
        let clone_dir = tempfile::tempdir().expect("clone tempdir");
        let repo_path = clone_dir.path().join("repo");
        assert!(
            anodizer_core::test_helpers::output_with_spawn_retry(
                || {
                    let mut cmd = Command::new("git");
                    cmd.args(["clone", &bare.path().to_string_lossy()])
                        .arg(&repo_path);
                    cmd
                },
                "git",
            )
            .status
            .success()
        );

        revert_commit_in(&repo_path, "HEAD", Path::new(".")).expect(
            "revert must succeed even with no ambient GIT_AUTHOR_*/GIT_COMMITTER_* env, \
             no global config, and no system config -- the fix must supply an explicit \
             identity on the git-revert child, or this fails with 'Author identity unknown'",
        );

        let log_out = anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.args(["log", "-1", "--pretty=%s"])
                    .current_dir(&repo_path);
                cmd
            },
            "git",
        );
        let subject = String::from_utf8_lossy(&log_out.stdout).trim().to_string();
        assert!(
            subject.starts_with("Revert"),
            "expected HEAD to be a revert commit, got subject={subject:?}"
        );
    }
}
