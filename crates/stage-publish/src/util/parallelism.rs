//! Shared rollback fan-out primitives used by every publisher whose
//! rollback path issues one network/git call per recorded target.
//!
//! Artifactory's rollback first established the cap; promoting it here
//! lets the git-revert publishers (homebrew / scoop / nix / aur) and
//! any future publisher reuse the same operator-friendly limit and the
//! same [`std::thread::scope`] fan-out shape without copy-pasting the
//! loop.
//!
//! See [`crate::util::git_revert`] for the per-target work the
//! git-revert publishers drive through this primitive.

use crate::publisher_helpers::count_noun;
use anodizer_core::config::RepositoryConfig;
use anodizer_core::context::Context;
use anodizer_core::log::StageLogger;
use anodizer_core::retry::RetryPolicy;
use std::sync::Mutex;
use std::thread::ScopedJoinHandle;
use std::time::Instant;

use super::git_revert::{RevertOutcome, RevertTarget, run_git_revert_and_push};

// `lock_recover` is the canonical poisoned-mutex recovery helper in
// `anodizer_core::parallel`; re-exported here so existing `crate::util::lock_recover`
// call sites in sibling publisher modules keep compiling without a path change.
pub(crate) use anodizer_core::parallel::lock_recover;

/// Join a scoped worker thread, warning on a panic instead of silently
/// dropping the join error, and report whether it panicked.
///
/// `label` names the publisher / phase so operators can correlate the
/// log with the surrounding summary. The panic payload's most common
/// shapes (`&'static str` / `String`) are downcast to a readable message;
/// other payload types fall back to `{:?}`, so no payload is lost.
///
/// A rollback caller records each target the panicked worker had not
/// settled as left in place: the worker never reported what became of it,
/// so the target may still be published.
///
/// Accepts [`ScopedJoinHandle`]
/// because every caller drives workers through [`std::thread::scope`]
/// — that's what makes it safe to borrow `&Mutex` / `&StageLogger`
/// across thread boundaries without a `'static` bound.
#[must_use = "a panicked rollback worker leaves its unsettled targets in place"]
pub(crate) fn join_or_panicked<'scope, T>(
    h: ScopedJoinHandle<'scope, T>,
    log: &StageLogger,
    label: &str,
) -> bool {
    match h.join() {
        Ok(_) => false,
        Err(panic_payload) => {
            let msg = if let Some(s) = panic_payload.downcast_ref::<&'static str>() {
                (*s).to_string()
            } else if let Some(s) = panic_payload.downcast_ref::<String>() {
                s.clone()
            } else {
                format!("{:?}", panic_payload)
            };
            log.warn(&format!("{label} worker thread panicked: {msg}"));
            true
        }
    }
}

/// Run `work` on every job, at most [`ROLLBACK_PARALLELISM`] at a time, each
/// on its own thread inheriting the caller's retry scope, and return the
/// index of every job whose worker panicked (each warned about through
/// [`join_or_panicked`]).
///
/// A rollback records the target of each returned job as left in place, so
/// a crashed worker never drops a target from its outcome.
pub(crate) fn fan_out_rollback_jobs<J: Sync>(
    jobs: &[J],
    log: &StageLogger,
    label: &str,
    work: impl Fn(&J) + Sync,
) -> Vec<usize> {
    let retry_scope = anodizer_core::retry::current_scope();
    let work = &work;
    let mut panicked = Vec::new();
    for (chunk_index, chunk) in jobs.chunks(ROLLBACK_PARALLELISM).enumerate() {
        std::thread::scope(|s| {
            let handles: Vec<_> = chunk
                .iter()
                .map(|job| {
                    let retry_scope = retry_scope.clone();
                    s.spawn(move || {
                        let _scope = anodizer_core::retry::RetryScope::inherit(retry_scope);
                        work(job);
                    })
                })
                .collect();
            for (i, h) in handles.into_iter().enumerate() {
                if join_or_panicked(h, log, label) {
                    panicked.push(chunk_index * ROLLBACK_PARALLELISM + i);
                }
            }
        });
    }
    panicked
}

/// Maximum concurrent rollback workers per publisher.
///
/// Chosen to match the scale at which v0.2.0's 143-artifact
/// artifactory cascade case becomes operator-usable (~36 batches of
/// 4 at 30s/req) without exhausting any reasonable remote rate
/// limit. The git-revert + push pattern is bounded by the user's
/// network and the git remote's per-IP push rate, both of which 4
/// stays comfortably under.
pub(crate) const ROLLBACK_PARALLELISM: usize = 4;

/// What a fan-out did, per target.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct RevertCounts {
    pub reverted: usize,
    /// Targets already undone: the recorded commit is no longer on the
    /// branch, or a revert of it already is (see
    /// [`super::git_revert::RevertOutcome::AlreadyUndone`]).
    pub already_undone: usize,
    /// Each target left in place, as `<target> (<repo>)`: the revert failed,
    /// its credential did not resolve, or its worker panicked.
    pub failed: Vec<String>,
    /// Each target whose record names no pushed commit, as
    /// `<target> (<repo>)`: no rollback can tell which commit to revert.
    pub unrecorded: Vec<String>,
}

impl RevertCounts {
    /// Name every target the fan-out could not undo in `outcome`.
    pub(crate) fn record_into(&self, outcome: &mut anodizer_core::RollbackOutcome) {
        for t in &self.failed {
            outcome.left_in_place(t.clone());
        }
        for t in &self.unrecorded {
            outcome.left_by_design(t.clone());
        }
    }
}

/// How a revert target is named in a rollback's outcome.
pub(crate) fn revert_label(target: &str, repo_url: &str) -> String {
    format!("{target} ({repo_url})")
}

/// Fan out [`run_git_revert_and_push`] across `targets` under the
/// [`ROLLBACK_PARALLELISM`] cap.
///
/// Targets on one `(repo_url, branch)` are reverted by one worker, newest
/// recorded first, so two pushes to one tap never race each other's push.
///
/// `publisher` and `env_var_hint` are forwarded to the canonical
/// [`crate::publisher_helpers::rollback_failure_warning_msg`] so the
/// per-failure warn line names the env var (or AUR SSH key) the
/// operator must restore.
///
/// Each chunk uses [`std::thread::scope`] (no `'static` bounds
/// needed; the `&[RevertTarget]` and `&StageLogger` slice references
/// remain valid for the lifetime of the scope). Failures are
/// captured by counter increment + warn and the loop keeps going: one
/// auth failure on target 1 must not skip targets 2..n.
pub(crate) fn run_revert_targets_parallel(
    targets: &[RevertTarget],
    source_root: &std::path::Path,
    publisher: &str,
    env_var_hint: Option<&str>,
    retry: &RetryPolicy,
    deadline: Option<Instant>,
    log: &StageLogger,
) -> RevertCounts {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (i, target) in targets.iter().enumerate() {
        match groups.iter_mut().find(|g| {
            targets[g[0]].repo_url == target.repo_url && targets[g[0]].branch == target.branch
        }) {
            // Newest first: the record lists pushes in the order made.
            Some(group) => group.insert(0, i),
            None => groups.push(vec![i]),
        }
    }
    // The flags mark each target a worker reported on, so a panicked
    // worker's remaining targets are recorded as left in place.
    let state = Mutex::new((RevertCounts::default(), vec![false; targets.len()]));
    let panicked = fan_out_rollback_jobs(&groups, log, publisher, |group| {
        for &i in group {
            let target = &targets[i];
            let label = revert_label(&target.target, &target.repo_url);
            log.status(&format!(
                "reverting and pushing {} for {} ({})",
                target.target, publisher, target.repo_url
            ));
            let result = run_git_revert_and_push(target, source_root, retry, deadline, log);
            let mut st = lock_recover(&state, log, publisher);
            match result {
                Ok(RevertOutcome::Reverted) => st.0.reverted += 1,
                Ok(RevertOutcome::AlreadyUndone(why)) => {
                    st.0.already_undone += 1;
                    log.status(&format!(
                        "{publisher} rollback found {} ({}) already undone: {why}",
                        target.target, target.repo_url
                    ));
                }
                Ok(RevertOutcome::Unrecorded(why)) => {
                    st.0.unrecorded.push(label);
                    log.warn(&format!(
                        "{publisher} rollback left {} ({}) in place: {why}",
                        target.target, target.repo_url
                    ));
                }
                Err(err) => {
                    st.0.failed.push(label);
                    log.warn(&crate::publisher_helpers::rollback_failure_warning_msg(
                        publisher,
                        &target.target,
                        &target.repo_url,
                        &err,
                        env_var_hint,
                    ));
                }
            }
            st.1[i] = true;
        }
    });
    {
        let mut st = lock_recover(&state, log, publisher);
        for g in panicked {
            for &i in &groups[g] {
                if !st.1[i] {
                    st.1[i] = true;
                    let t = &targets[i];
                    st.0.failed.push(revert_label(&t.target, &t.repo_url));
                }
            }
        }
    }
    // A worker that panicked holding the guard poisons it; its group's
    // targets were already counted as failed above, so the counts stand.
    state
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .0
}

/// Read-only view of a token-authenticated git-revert rollback target.
///
/// Every "token publisher" (scoop / homebrew / nix) records the same field
/// set in its evidence snapshot — `target` / `repo_url` / `branch` /
/// `token_env_var` — and reverts via an HTTPS clone authenticated by a
/// `token_env_var`-named secret. This trait lets
/// [`run_token_revert_rollback`] map any such snapshot into the shared
/// [`RevertTarget`] without re-typing the conversion per publisher.
///
/// The AUR publisher is deliberately NOT a `TokenRevertTarget`: it
/// authenticates with SSH key material (`private_key` + `ssh_command`)
/// resolved from config at rollback time (it reads no HTTPS token env var), so it
/// keeps its own `rollback()` body while still sharing the
/// [`run_revert_targets_parallel`] fan-out core.
pub(crate) trait TokenRevertTarget {
    /// Per-target label (crate / formula / cask / manifest name) printed in
    /// rollback warn lines.
    fn target(&self) -> &str;
    /// HTTPS clone URL of the publisher-owned repo to revert.
    fn repo_url(&self) -> &str;
    /// Branch the publish pushed to; `None` means the cloned default branch.
    fn branch(&self) -> Option<&str>;
    /// NAME of the env var holding the rollback re-clone token (never the
    /// token VALUE — that is resolved from the live env at rollback time).
    fn token_env_var(&self) -> Option<&str>;
    /// The commit the publish pushed; `None` on a record written before
    /// it was recorded.
    fn commit(&self) -> Option<&str>;
}

macro_rules! impl_token_revert_target {
    ($t:ty) => {
        impl TokenRevertTarget for $t {
            fn target(&self) -> &str {
                &self.target
            }
            fn repo_url(&self) -> &str {
                &self.repo_url
            }
            fn branch(&self) -> Option<&str> {
                self.branch.as_deref()
            }
            fn token_env_var(&self) -> Option<&str> {
                self.token_env_var.as_deref()
            }
            fn commit(&self) -> Option<&str> {
                self.commit.as_deref()
            }
        }
    };
}

impl_token_revert_target!(anodizer_core::publish_evidence::ScoopTargetSnapshot);
impl_token_revert_target!(anodizer_core::publish_evidence::HomebrewTargetSnapshot);
impl_token_revert_target!(anodizer_core::publish_evidence::NixTargetSnapshot);

/// The one summary line every git-revert publisher prints.
///
/// `noun` is the singular unit (`tap`, `bucket`, `overlay`, `repo`); its
/// plural is formed with a plain `s`, which every revert unit takes.
pub(crate) fn revert_summary_line(publisher: &str, noun: &str, counts: &RevertCounts) -> String {
    let plural = format!("{noun}s");
    format!(
        "{publisher} rollback reverted {}, {} already undone, {} with no recorded commit, {}",
        count_noun(counts.reverted, noun, &plural),
        count_noun(counts.already_undone, noun, &plural),
        count_noun(counts.unrecorded.len(), noun, &plural),
        count_noun(counts.failed.len(), "failure", "failures")
    )
}

/// Drive the full token-publisher rollback for a set of already-deduped
/// [`TokenRevertTarget`]s: resolve each target's token the way the publish
/// resolved it ([`rollback_push_token`]), map to [`RevertTarget`], fan out
/// [`run_revert_targets_parallel`], and emit the per-publisher summary line.
///
/// Collapses the byte-identical `rollback()` bodies of scoop / homebrew /
/// nix into one call. The caller supplies the decode + dedup (its evidence
/// variant and `(repo_url, branch, commit)` dedup are publisher-typed) plus the
/// publisher's nouns:
/// - `repos` — every `repository:` block the publisher's config holds; the
///   one that names a target's repository supplies its `repository.token`.
/// - `default_env_hint` — token env var named in failure warns when a
///   target carries none (e.g. `HOMEBREW_TAP_TOKEN`).
/// - `empty_evidence_noun` — what the empty-evidence warn calls the missing
///   targets (e.g. `tap clone targets`).
/// - `reverted_noun` — the singular unit counted in the summary line (e.g.
///   `tap` → `reverted 1 tap` / `reverted 2 taps`); it must take a plain `s`
///   plural.
pub(crate) fn run_token_revert_rollback<T: TokenRevertTarget>(
    ctx: &Context,
    deduped_targets: &[T],
    repos: &[&RepositoryConfig],
    publisher: &str,
    default_env_hint: &str,
    empty_evidence_noun: &str,
    reverted_noun: &str,
) -> anyhow::Result<()> {
    let log = ctx.logger("publish");
    if deduped_targets.is_empty() {
        log.warn(&crate::publisher_helpers::rollback_empty_warning_msg(
            ctx,
            publisher,
            empty_evidence_noun,
        ));
        return Ok(());
    }
    // Resolve auth tokens at rollback time — never persisted in evidence.
    // `token_env_var` is only the NAME of the env var; the value lives in
    // the injected env source.
    let mut unresolved: Vec<String> = Vec::new();
    let prepared: Vec<RevertTarget> = deduped_targets
        .iter()
        .filter_map(|t| {
            let token = match rollback_push_token(ctx, repos, t.repo_url(), t.token_env_var()) {
                Ok(token) => token,
                Err(e) => {
                    log.warn(&format!(
                        "{publisher} rollback of '{}' failed — {e:#}",
                        t.target()
                    ));
                    unresolved.push(revert_label(t.target(), t.repo_url()));
                    return None;
                }
            };
            Some(RevertTarget {
                target: t.target().to_string(),
                repo_url: t.repo_url().to_string(),
                branch: t.branch().map(str::to_string),
                commit: t.commit().map(str::to_string),
                token,
                private_key: None,
                ssh_command: None,
            })
        })
        .collect();
    // Every target in one publisher's rollback carries the same env-var hint
    // by construction; the first target's is representative.
    let env_hint = deduped_targets
        .first()
        .and_then(|t| t.token_env_var())
        .unwrap_or(default_env_hint);
    // Resolved on the dispatching thread: the wall-clock budget is anchored in
    // a thread-local the fan-out's worker threads cannot see, so reading it
    // inside a worker would silently restart the budget per target.
    let mut counts = run_revert_targets_parallel(
        &prepared,
        &ctx.project_dir(),
        publisher,
        Some(env_hint),
        &ctx.retry_policy(),
        ctx.retry_deadline(),
        &log,
    );
    counts.failed.extend(unresolved);
    log.status(&revert_summary_line(publisher, reverted_noun, &counts));
    let mut outcome = anodizer_core::RollbackOutcome::new(publisher);
    counts.record_into(&mut outcome);
    outcome.into_result()
}

/// The credential [`run_token_revert_rollback`] would push each of
/// `targets` back with, in order: the rollback gate of scoop, homebrew and
/// nix reads the same resolution the rollback does.
pub(crate) fn token_revert_credentials<T: TokenRevertTarget>(
    ctx: &Context,
    targets: &[T],
    repos: &[&RepositoryConfig],
) -> Vec<anyhow::Result<Option<String>>> {
    targets
        .iter()
        .map(|t| rollback_push_token(ctx, repos, t.repo_url(), t.token_env_var()))
        .collect()
}

/// The token a rollback pushes to `repo_url` with: the push token of the
/// `repository:` block among `repos` that names that repository
/// ([`crate::util::resolve_repo_token`], so a `repository.token` the publish
/// used is used again), else the chain the publish falls through to without
/// one ([`crate::util::config::resolve_token`]). A `repository.token` that does not
/// render is an error.
fn rollback_push_token(
    ctx: &Context,
    repos: &[&RepositoryConfig],
    repo_url: &str,
    env_var: Option<&str>,
) -> anyhow::Result<Option<String>> {
    crate::util::resolve_repo_token(ctx, repository_for_url(ctx, repos, repo_url), env_var)
}

/// The block among `repos` whose `owner` and `name` (rendered) name the
/// GitHub repository `repo_url` a publish recorded. Owner and name compare
/// without regard to case, as GitHub resolves them.
fn repository_for_url<'a>(
    ctx: &Context,
    repos: &[&'a RepositoryConfig],
    repo_url: &str,
) -> Option<&'a RepositoryConfig> {
    let render = |s: &str| {
        ctx.render_template(s)
            .unwrap_or_else(|_| s.to_string())
            .trim()
            .to_string()
    };
    repos.iter().copied().find(|r| {
        crate::util::resolve_repo_owner_name(Some(r)).is_some_and(|(owner, name)| {
            let url = anodizer_core::github_host::clone_url(
                ctx.config.github_urls.as_ref(),
                &render(&owner),
                &render(&name),
            );
            url.eq_ignore_ascii_case(repo_url)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Single-attempt ladder: the fan-out tests drive local bare remotes with
    /// deterministic outcomes, so a retry would only add wall-clock.
    const TEST_PUSH_RETRY: RetryPolicy = RetryPolicy {
        max_attempts: 1,
        base_delay: std::time::Duration::from_millis(0),
        max_delay: std::time::Duration::from_millis(0),
    };
    use anodizer_core::log::{StageLogger, Verbosity};
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Build a bare remote with one commit on `master`, suitable as a
    /// target for `run_git_revert_and_push`. Returns the bare-repo path
    /// (usable as `repo_url`) plus the two TempDir holders to keep on
    /// the test's stack.
    fn bare_with_one_commit() -> (String, tempfile::TempDir, tempfile::TempDir) {
        let bare = tempfile::tempdir().expect("bare");
        let work = tempfile::tempdir().expect("work");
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
            vec!["config", "user.email", "t@example.invalid"],
            vec!["config", "user.name", "T"],
        ] {
            anodizer_core::test_helpers::git_test_ok(work.path(), &args);
        }
        std::fs::write(work.path().join("README"), "hi\n").unwrap();
        for args in [vec!["add", "README"], vec!["commit", "-m", "initial"]] {
            anodizer_core::test_helpers::git_test_ok(work.path(), &args);
        }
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
        (bare.path().to_string_lossy().into_owned(), bare, work)
    }

    /// Build a target pointed at the given URL. Local-path URLs (which
    /// don't start with `https://`) take the SSH dispatch branch inside
    /// `run_git_revert_and_push`, which is fine for local bare remotes.
    fn target(label: &str, url: &str) -> RevertTarget {
        // The bare remote holds one commit, so that commit is the pushed one.
        let commit = if std::path::Path::new(url).is_dir() {
            Some(head_of(url))
        } else {
            Some("0123456789abcdef0123456789abcdef01234567".into())
        };
        RevertTarget {
            target: label.into(),
            repo_url: url.into(),
            branch: Some("master".into()),
            commit,
            token: None,
            private_key: None,
            ssh_command: None,
        }
    }

    fn head_of(repo: &str) -> String {
        let out = anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.args(["rev-parse", "master"]).current_dir(repo);
                cmd
            },
            "git",
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Two pushes to one branch are two records; both are reverted, by one
    /// worker, and a record without a commit is counted as skipped and
    /// warned about, and does not fail.
    #[test]
    fn two_pushes_to_one_branch_are_both_reverted_and_an_old_record_is_skipped() {
        let (log, cap) = StageLogger::with_capture("test", Verbosity::Normal);
        let (url, _bare, work) = bare_with_one_commit();
        let first = head_of(&url);
        std::fs::write(work.path().join("second"), "2\n").unwrap();
        for args in [
            vec!["add", "second"],
            vec!["commit", "-m", "second push"],
            vec!["push", "origin", "master"],
        ] {
            anodizer_core::test_helpers::git_test_ok(work.path(), &args);
        }
        let second = head_of(&url);
        let mut a = target("a", &url);
        a.commit = Some(first);
        let mut b = target("b", &url);
        b.commit = Some(second);
        let mut old = target("old", &url);
        old.commit = None;

        let counts = run_revert_targets_parallel(
            &[a, b, old],
            std::path::Path::new("."),
            "homebrew",
            Some("HB"),
            &TEST_PUSH_RETRY,
            None,
            &log,
        );
        assert_eq!(
            counts,
            RevertCounts {
                reverted: 2,
                already_undone: 0,
                failed: Vec::new(),
                unrecorded: vec![format!("old ({url})")],
            }
        );
        let warns: Vec<String> = cap
            .all_messages()
            .into_iter()
            .filter_map(|(lvl, m)| (lvl == anodizer_core::log::LogLevel::Warn).then_some(m))
            .collect();
        assert_eq!(warns.len(), 1, "{warns:?}");
        assert!(
            warns[0].starts_with("homebrew rollback left old (")
                && warns[0].contains("names no pushed commit"),
            "{}",
            warns[0]
        );
        let out = anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.args(["log", "--pretty=%s", "master"]).current_dir(&url);
                cmd
            },
            "git",
        );
        let subjects: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect();
        assert_eq!(
            subjects,
            [
                "Revert \"initial\"",
                "Revert \"second push\"",
                "second push",
                "initial"
            ]
        );
    }

    /// Empty input must return (0, 0) without spawning a scope.
    /// Guards against a panic in `chunks(0)`-like degenerate cases.
    #[test]
    fn run_revert_targets_parallel_handles_empty_slice() {
        let log = StageLogger::new("test", Verbosity::Normal);
        let counts = run_revert_targets_parallel(
            &[],
            std::path::Path::new("."),
            "homebrew",
            Some("X"),
            &TEST_PUSH_RETRY,
            None,
            &log,
        );
        assert_eq!(counts, RevertCounts::default());
    }

    /// Happy path: every target points at a real bare remote with a
    /// revertable HEAD. The fan-out must report `(N, 0)` and the bare
    /// remotes must each show a fresh `Revert "..."` commit at HEAD.
    #[test]
    fn run_revert_targets_parallel_counts_all_successes() {
        let log = StageLogger::new("test", Verbosity::Quiet);
        // Hold every TempDir on the test stack until after the call —
        // dropping a `bare` TempDir mid-flight would yank the remote.
        let remotes: Vec<_> = (0..3).map(|_| bare_with_one_commit()).collect();
        let targets: Vec<RevertTarget> = remotes
            .iter()
            .enumerate()
            .map(|(i, (url, _, _))| target(&format!("t{i}"), url))
            .collect();

        let counts = run_revert_targets_parallel(
            &targets,
            std::path::Path::new("."),
            "homebrew",
            Some("HB"),
            &TEST_PUSH_RETRY,
            None,
            &log,
        );
        assert_eq!(
            counts.reverted, 3,
            "all three targets should report success"
        );
        assert!(
            counts.failed.is_empty(),
            "no failures expected on clean bare remotes"
        );

        // Independently verify a revert commit reached each bare. Fresh
        // shallow clone + log -1 — same shape as git_revert.rs's
        // verification pattern.
        for (url, _, _) in &remotes {
            let verify = tempfile::tempdir().unwrap();
            assert!(
                anodizer_core::test_helpers::output_with_spawn_retry(
                    || {
                        let mut cmd = Command::new("git");
                        cmd.args(["clone", "--depth=2", url])
                            .arg(verify.path().join("repo"));
                        cmd
                    },
                    "git",
                )
                .status
                .success()
            );
            let out = anodizer_core::test_helpers::output_with_spawn_retry(
                || {
                    let mut cmd = Command::new("git");
                    cmd.args(["log", "-1", "--pretty=%s"])
                        .current_dir(verify.path().join("repo"));
                    cmd
                },
                "git",
            );
            let subject = String::from_utf8_lossy(&out.stdout).trim().to_string();
            assert!(
                subject.starts_with("Revert"),
                "expected revert commit on {url}, got subject={subject:?}"
            );
        }
    }

    /// Failure isolation: a bad URL must NOT short-circuit the other
    /// targets. The bad target reports as a failure (counter increments,
    /// warn emitted naming the env-var hint), while sibling targets
    /// still succeed.
    #[test]
    fn run_revert_targets_parallel_isolates_failures() {
        let (log, cap) = StageLogger::with_capture("test", Verbosity::Normal);
        let (good_url, _good_bare, _good_work) = bare_with_one_commit();
        let targets = vec![
            target("good", &good_url),
            // Local path that does not exist — clone will fail with
            // a non-zero exit, reported as a per-target error.
            target("bad", "/this/path/must/not/exist/anywhere/zzz.git"),
        ];

        let counts = run_revert_targets_parallel(
            &targets,
            std::path::Path::new("."),
            "scoop",
            Some("SCOOP_KEY"),
            &TEST_PUSH_RETRY,
            None,
            &log,
        );
        assert_eq!(counts.reverted, 1, "the good target must still complete");
        assert_eq!(
            counts.failed,
            ["bad (/this/path/must/not/exist/anywhere/zzz.git)"],
            "the bad target must register as a failure"
        );

        // The per-failure warn line is routed through
        // `publisher_helpers::rollback_failure_warning_msg`, which
        // embeds the publisher name and the env-var hint so the
        // operator knows which credential to restore.
        let warns: Vec<String> = cap
            .all_messages()
            .into_iter()
            .filter_map(|(lvl, m)| (lvl == anodizer_core::log::LogLevel::Warn).then_some(m))
            .collect();
        assert!(
            warns.iter().any(|m| m.contains("scoop")),
            "expected publisher name in warn, got: {warns:?}"
        );
        assert!(
            warns.iter().any(|m| m.contains("SCOOP_KEY")),
            "expected env-var hint in warn, got: {warns:?}"
        );
    }

    /// Chunking: more targets than `ROLLBACK_PARALLELISM` must all be
    /// processed, every batch included. This is the regression
    /// guard for the chunk-loop boundary (`chunks(cap)` must visit
    /// every chunk).
    #[test]
    fn run_revert_targets_parallel_processes_all_chunks() {
        let log = StageLogger::new("test", Verbosity::Quiet);
        // Pick a count strictly greater than the cap to exercise
        // ≥2 chunks. Cap is 4 at time of writing; 6 ⇒ 2 chunks (4 + 2).
        let n = ROLLBACK_PARALLELISM + 2;
        assert!(n > ROLLBACK_PARALLELISM, "must span >1 chunk");
        let remotes: Vec<_> = (0..n).map(|_| bare_with_one_commit()).collect();
        let targets: Vec<RevertTarget> = remotes
            .iter()
            .enumerate()
            .map(|(i, (url, _, _))| target(&format!("c{i}"), url))
            .collect();

        let counts = run_revert_targets_parallel(
            &targets,
            std::path::Path::new("."),
            "nix",
            None,
            &TEST_PUSH_RETRY,
            None,
            &log,
        );
        assert_eq!(
            counts.reverted, n,
            "every chunk's targets must be processed"
        );
        assert!(counts.failed.is_empty());
    }

    /// `join_or_panicked` on a worker that returned normally must NOT emit
    /// a warn — the join-error path is reserved for thread panics.
    #[test]
    fn join_or_panicked_silent_on_clean_return() {
        let (log, cap) = StageLogger::with_capture("test", Verbosity::Normal);
        let counter = AtomicUsize::new(0);
        std::thread::scope(|s| {
            let h = s.spawn(|| {
                counter.fetch_add(1, Ordering::SeqCst);
            });
            assert!(!join_or_panicked(h, &log, "publisher-X"));
        });
        assert_eq!(counter.load(Ordering::SeqCst), 1, "worker must have run");
        assert_eq!(cap.warn_count(), 0, "clean join must not warn");
    }

    /// `join_or_panicked` on a panicking worker must emit one warn line
    /// naming the publisher label AND printing the panic payload as a
    /// readable string (the `Any { .. }` placeholder is a failure).
    #[test]
    fn join_or_panicked_logs_string_panic_payload() {
        let (log, cap) = StageLogger::with_capture("test", Verbosity::Normal);
        std::thread::scope(|s| {
            let h = s.spawn(|| {
                panic!("boom-from-worker");
            });
            assert!(join_or_panicked(h, &log, "publisher-Y"));
        });
        let warns: Vec<String> = cap
            .all_messages()
            .into_iter()
            .filter_map(|(lvl, m)| (lvl == anodizer_core::log::LogLevel::Warn).then_some(m))
            .collect();
        assert_eq!(warns.len(), 1, "exactly one warn for one panicked worker");
        let msg = &warns[0];
        assert!(
            msg.contains("publisher-Y"),
            "warn must name the publisher label, got: {msg}"
        );
        assert!(
            msg.contains("boom-from-worker"),
            "warn must print the panic payload, got: {msg}"
        );
    }

    /// A worker that panics is reported by its job's index across chunks,
    /// so the artifactory, krew and git-revert rollbacks record its target as
    /// left in place, and every other job still runs.
    #[test]
    fn a_panicked_rollback_worker_is_reported_by_its_job_index() {
        let (log, cap) = StageLogger::with_capture("test", Verbosity::Normal);
        let jobs: Vec<usize> = (0..ROLLBACK_PARALLELISM + 3).collect();
        let crash = [1, ROLLBACK_PARALLELISM + 1];
        let done = Mutex::new(Vec::new());
        let panicked = fan_out_rollback_jobs(&jobs, &log, "demo", |&j| {
            if crash.contains(&j) {
                panic!("job {j} crashed");
            }
            done.lock().unwrap().push(j);
        });
        assert_eq!(panicked, crash);
        assert_eq!(done.into_inner().unwrap().len(), jobs.len() - crash.len());
        assert_eq!(cap.warn_count(), 2);
    }

    /// `run_token_revert_rollback` delegates to the shared fan-out: every
    /// deduped [`TokenRevertTarget`] (here `ScoopTargetSnapshot`) is
    /// reverted exactly once and the per-publisher summary line is emitted
    /// with the supplied `reverted_noun`.
    #[test]
    fn run_token_revert_rollback_reverts_each_target_and_summarizes() {
        use anodizer_core::log::LogLevel;
        use anodizer_core::publish_evidence::ScoopTargetSnapshot;
        use anodizer_core::test_helpers::TestContextBuilder;

        let r0 = bare_with_one_commit();
        let r1 = bare_with_one_commit();
        let targets = vec![
            ScoopTargetSnapshot {
                pr_url: None,
                target: "a".into(),
                repo_url: r0.0.clone(),
                branch: Some("master".into()),
                token_env_var: None,
                commit: Some(head_of(&r0.0)),
            },
            ScoopTargetSnapshot {
                pr_url: None,
                target: "b".into(),
                repo_url: r1.0.clone(),
                branch: Some("master".into()),
                token_env_var: None,
                commit: Some(head_of(&r1.0)),
            },
        ];

        let mut ctx = TestContextBuilder::new().build();
        let cap = anodizer_core::log::LogCapture::new();
        ctx.with_log_capture(cap.clone());

        run_token_revert_rollback(
            &ctx,
            &targets,
            &[],
            "scoop",
            "SCOOP_BUCKET_TOKEN",
            "bucket clone targets",
            "bucket",
        )
        .expect("rollback should succeed on clean bare remotes");

        for url in [&r0.0, &r1.0] {
            let verify = tempfile::tempdir().unwrap();
            assert!(
                anodizer_core::test_helpers::output_with_spawn_retry(
                    || {
                        let mut cmd = Command::new("git");
                        cmd.args(["clone", "--depth=2", url])
                            .arg(verify.path().join("repo"));
                        cmd
                    },
                    "git",
                )
                .status
                .success()
            );
            let out = anodizer_core::test_helpers::output_with_spawn_retry(
                || {
                    let mut cmd = Command::new("git");
                    cmd.args(["log", "-1", "--pretty=%s"])
                        .current_dir(verify.path().join("repo"));
                    cmd
                },
                "git",
            );
            let subject = String::from_utf8_lossy(&out.stdout).trim().to_string();
            assert!(
                subject.starts_with("Revert"),
                "expected a revert commit on {url}, got subject={subject:?}"
            );
        }

        let status: Vec<String> = cap
            .all_messages()
            .into_iter()
            .filter_map(|(lvl, m)| (lvl == LogLevel::Status).then_some(m))
            .collect();
        assert!(
            status
                .iter()
                .any(|m| m == "scoop rollback reverted 2 buckets, 0 buckets already undone, 0 buckets with no recorded commit, 0 failures"),
            "expected the canonical summary line, got: {status:?}"
        );
    }

    /// Empty (deduped) evidence emits the canonical empty-evidence warn —
    /// naming the publisher and the supplied clone-target noun — and no
    /// summary line, without spawning any clone.
    #[test]
    fn run_token_revert_rollback_empty_evidence_warns() {
        use anodizer_core::log::LogLevel;
        use anodizer_core::publish_evidence::NixTargetSnapshot;
        use anodizer_core::test_helpers::TestContextBuilder;

        let mut ctx = TestContextBuilder::new().build();
        let cap = anodizer_core::log::LogCapture::new();
        ctx.with_log_capture(cap.clone());

        let empty: Vec<NixTargetSnapshot> = Vec::new();
        run_token_revert_rollback(
            &ctx,
            &empty,
            &[],
            "nix",
            "NIX_PKGS_TOKEN",
            "overlay clone targets",
            "overlay",
        )
        .expect("empty rollback is a no-op success");

        let warns: Vec<String> = cap
            .all_messages()
            .into_iter()
            .filter_map(|(lvl, m)| (lvl == LogLevel::Warn).then_some(m))
            .collect();
        assert_eq!(warns.len(), 1, "exactly one empty-evidence warn: {warns:?}");
        assert!(
            warns[0].contains("nix") && warns[0].contains("overlay clone targets"),
            "warn must name publisher + noun, got: {warns:?}"
        );
        assert_eq!(cap.status_count(), 0, "empty path emits no summary line");
    }

    /// A target carrying no `token_env_var` falls back to the supplied
    /// `default_env_hint`, which must appear in the per-failure warn so the
    /// operator knows which credential to restore.
    #[test]
    fn run_token_revert_rollback_failure_warn_uses_default_env_hint() {
        use anodizer_core::log::LogLevel;
        use anodizer_core::publish_evidence::ScoopTargetSnapshot;
        use anodizer_core::test_helpers::TestContextBuilder;

        let mut ctx = TestContextBuilder::new().build();
        let cap = anodizer_core::log::LogCapture::new();
        ctx.with_log_capture(cap.clone());

        let targets = vec![ScoopTargetSnapshot {
            pr_url: None,
            target: "bad".into(),
            // Local path that does not exist — clone fails, producing a
            // per-target failure warn.
            repo_url: "/this/path/must/not/exist/anywhere/zzz.git".into(),
            branch: Some("master".into()),
            token_env_var: None,
            commit: Some("0123456789abcdef0123456789abcdef01234567".into()),
        }];

        let err = run_token_revert_rollback(
            &ctx,
            &targets,
            &[],
            "scoop",
            "SCOOP_BUCKET_TOKEN",
            "bucket clone targets",
            "bucket",
        )
        .expect_err("a per-target git-revert failure must be returned as Err so the caller's rollback summary counts it as failed");
        assert!(
            format!("{err:#}").starts_with(
                "scoop rollback left 1 target in place: bad (/this/path/must/not/exist/anywhere/zzz.git); "
            ),
            "error should name the target left in place: {err:#}"
        );

        let warns: Vec<String> = cap
            .all_messages()
            .into_iter()
            .filter_map(|(lvl, m)| (lvl == LogLevel::Warn).then_some(m))
            .collect();
        assert!(
            warns.iter().any(|m| m.contains("SCOOP_BUCKET_TOKEN")),
            "default env hint must appear in the failure warn, got: {warns:?}"
        );
    }
}
