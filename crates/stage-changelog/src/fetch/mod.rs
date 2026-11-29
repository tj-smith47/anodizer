//! Commit-fetching backends.
//!
//! `mod.rs` contains the local-git path (`fetch_git_commits`,
//! `fetch_git_commits_in_paths`, `parse_git_log_records`) and small helpers
//! shared across backends (`relative_filter`, `should_preempt_scm_to_git`).
//! The per-SCM compare-API fetchers live in sibling files.

use anodizer_core::run::RecordedCommand as _;
use anyhow::{Context as _, Result};

use anodizer_core::git::{
    get_all_commits_paths_in, get_all_commits_paths_with_files_in, get_commits_between_paths_in,
    get_commits_between_paths_with_files_in, get_commits_reachable_paths_in,
    get_commits_reachable_paths_with_files_in,
};
use anodizer_core::log::StageLogger;

use crate::group::{CommitInfo, extract_co_authors, parse_commit_message};

mod crate_commits;
pub(crate) mod gitea;
pub(crate) mod github;
pub(crate) mod gitlab;

pub(crate) use crate_commits::*;
pub(crate) use gitea::fetch_gitea_commits;
pub(crate) use github::fetch_github_commits;
pub(crate) use gitlab::fetch_gitlab_commits;

/// Translate `crate_path` into a path relative to `workspace_root` for use as
/// a `git log -- <path>` filter. Returns `None` for the workspace-root crate
/// itself (which would be `.` or empty) so the caller can omit `--`.
pub(crate) fn relative_filter(
    workspace_root: &std::path::Path,
    crate_path: &std::path::Path,
) -> Option<String> {
    let rel = crate_path
        .strip_prefix(workspace_root)
        .unwrap_or(crate_path);
    let s = rel.to_string_lossy().to_string();
    if s.is_empty() || s == "." {
        None
    } else {
        Some(s)
    }
}

/// Build the shared `git log` argument vector for `from..to` over `paths`.
///
/// `paths` empty ⇒ no `--` pathspec (whole repo). Range follows the same
/// two-dot semantics documented on [`fetch_git_commits_in_paths`].
fn git_log_args(
    workspace_root: &std::path::Path,
    from: Option<&str>,
    to: Option<&str>,
    paths: &[String],
    name_only: bool,
) -> (Vec<String>, String) {
    let upper = to.unwrap_or("HEAD");
    let range = match from {
        Some(t) => format!(
            "{}..{}",
            anodizer_core::git::tag_rev_in(workspace_root, t),
            upper
        ),
        None => upper.to_string(),
    };
    let mut args: Vec<String> = vec![
        "-C".into(),
        workspace_root.to_string_lossy().into_owned(),
        "-c".into(),
        "log.showSignature=false".into(),
    ];
    if name_only {
        // Without this, git octal-quotes a non-ASCII file name
        // ("caf\303\251.rs") and the `changelog.paths` intersect misses it.
        args.push("-c".into());
        args.push("core.quotePath=false".into());
    }
    args.push("log".into());
    if name_only {
        args.push("--name-only".into());
    }
    args.push(anodizer_core::git::COMMIT_RECORD_FORMAT.into());
    args.push(range.clone());
    if !paths.is_empty() {
        // Each scope entry is a crate directory or a workspace manifest the
        // run derived, so it is handed to git as the file name it is.
        args.push("--".into());
        args.extend(paths.iter().map(anodizer_core::git::literal_pathspec));
    }
    (args, range)
}

/// Run the shared `git log`, mapping a bad-revision exit to a fail-loud error
/// and any other non-zero exit to "no commits". Returns the raw stdout.
fn run_git_log(args: &[String], range: &str) -> Result<Option<String>> {
    let out = anodizer_core::git::git_command()
        .args(args.iter().map(|s| s.as_str()))
        .recorded_output()
        .with_context(|| "failed to invoke git log".to_string())?;
    if !out.status.success() {
        let stderr =
            anodizer_core::git::shown_git_text(&String::from_utf8_lossy(&out.stderr), args);
        // A typo'd or nonexistent `from`/`to` ref must be reported as an error
        // rather than a silently-empty changelog: git names it an
        // unknown/ambiguous revision. Any other non-zero exit (e.g. an empty
        // range on git versions that exit non-zero for that) is still treated
        // as "no commits".
        if is_bad_revision(&stderr) {
            anyhow::bail!("git log failed for range {:?}: {}", range, stderr.trim());
        }
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(&out.stdout).into_owned()))
}

/// Fetch commits in `from..to` filtered to every path in `paths`
/// (`git log -- p1 p2 ...`); `paths` empty ⇒ whole repo.
///
/// The range follows git's `<from>..<to>` two-dot semantics:
/// - `from = Some, to = Some` → `<from>..<to>`
/// - `from = Some, to = None` → `<from>..HEAD`
/// - `from = None, to = Some` → `<to>` (all ancestors of `to`)
/// - `from = None, to = None` → `HEAD`
///
/// A non-zero git exit (e.g. an unknown tag, an empty range) is treated as
/// "no commits" rather than an error, matching the changelog stage's
/// best-effort history read; a bad-revision exit fails loud.
pub(crate) fn fetch_git_commits_in_paths(
    workspace_root: &std::path::Path,
    from: Option<&str>,
    to: Option<&str>,
    paths: &[String],
) -> Result<Vec<anodizer_core::git::Commit>> {
    let (args, range) = git_log_args(workspace_root, from, to, paths, false);
    match run_git_log(&args, &range)? {
        Some(text) => Ok(parse_git_log_records(&text)),
        None => Ok(Vec::new()),
    }
}

/// `--name-only` sibling of [`fetch_git_commits_in_paths`]: each commit is
/// paired with its touched files for the precise `changelog.paths` glob
/// intersect over the directory pathspec.
pub(crate) fn fetch_git_commits_with_files_in(
    workspace_root: &std::path::Path,
    from: Option<&str>,
    to: Option<&str>,
    paths: &[String],
) -> Result<Vec<anodizer_core::git::CommitWithFiles>> {
    let (args, range) = git_log_args(workspace_root, from, to, paths, true);
    match run_git_log(&args, &range)? {
        Some(text) => Ok(anodizer_core::git::parse_commit_output_with_files(&text)),
        None => Ok(Vec::new()),
    }
}

/// Whether git's stderr names an unknown/ambiguous revision — the signature of
/// a typo'd or nonexistent `from`/`to` ref, as opposed to a genuinely empty
/// commit range. Matched case-insensitively against the phrases git emits
/// across versions.
fn is_bad_revision(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("unknown revision")
        || lower.contains("ambiguous argument")
        || lower.contains("bad revision")
        || lower.contains("fatal: ambiguous")
}

/// Decode `anodizer_core::git::COMMIT_RECORD_FORMAT` git-log output into `Commit`s by
/// delegating to the single core record decoder
/// (`anodizer_core::git::parse_commit_output`), so the body / author handling
/// can never drift from the rest of the changelog pipeline.
/// Push `info` and, under `changelog.expand_squash_merges`, one entry per
/// subject its squash-merge body lists (`anodizer_core::git::squashed_subjects`),
/// each carrying the commit's hash, author and login and no co-authors. Every
/// commit source — the git log and the three SCM compare APIs — goes through
/// here, so the knob reads the same on all of them.
pub(crate) fn push_with_squashed(
    out: &mut Vec<CommitInfo>,
    info: CommitInfo,
    message: &str,
    expand_squash_merges: bool,
) {
    let (subject, body) = message.split_once('\n').unwrap_or((message, ""));
    let bullets = if expand_squash_merges {
        anodizer_core::git::squashed_subjects(subject.trim(), body.trim())
    } else {
        Vec::new()
    };
    let template = CommitInfo {
        co_authors: Vec::new(),
        ..info.clone()
    };
    out.push(info);
    out.extend(bullets.iter().map(|bullet| {
        let parsed = parse_commit_message(bullet);
        CommitInfo {
            kind: parsed.kind,
            description: parsed.description,
            raw_message: parsed.raw_message,
            ..template.clone()
        }
    }));
}

pub(crate) fn parse_git_log_records(text: &str) -> Vec<anodizer_core::git::Commit> {
    anodizer_core::git::parse_commit_output(text)
}
// Helper: SCM pre-empt decision

/// Returns `true` when an SCM-mode changelog should pre-empt to the git
/// fallback because there is no previous tag to compare against.
///
/// Resolve the commit source: for `use: github` / `use: gitlab` /
/// `use: gitea`, when `ctx.Git.PreviousTag == ""`, it warns and returns the
/// git changeloger directly instead of issuing an SCM compare-API call (which
/// would 404 / produce nothing useful with no base ref). The pre-empt also
/// avoids transient API failures interrupting a first release.
pub(crate) fn should_preempt_scm_to_git(
    use_github: bool,
    use_gitlab: bool,
    use_gitea: bool,
    prev_tag: &Option<String>,
) -> bool {
    (use_github || use_gitlab || use_gitea) && prev_tag.is_none()
}

// Helper: fetch commits from local git

/// Fetch git commits scoped by `scope.dirs`, then apply the precise
/// `changelog.paths` glob intersect ([`anodizer_core::changelog_scope::ChangelogScope::narrow`]).
///
/// Only called when `scope.narrow.is_some()`: it fetches the commits' touched
/// files via `git log --name-only` (bounded by the same directory pathspec the
/// metadata-only path uses) and drops commits whose every touched file falls
/// outside the configured `changelog.paths` globs. The result is the exact
/// intersection of the derived directory scope with the glob filter.
///
/// `workspace_root` is the explicit repo root the fetch runs against — passed
/// in rather than read from the process cwd so the narrowed path matches the
/// engine-backed fetch and does not depend on implicit cwd.
pub(crate) fn fetch_git_commits_narrowed(
    workspace_root: &std::path::Path,
    prev_tag: &Option<String>,
    to: Option<&str>,
    scope: &anodizer_core::changelog_scope::ChangelogScope,
    crate_name: &str,
    log: &StageLogger,
    expand_squash_merges: bool,
) -> Result<Vec<CommitInfo>> {
    let paths = scope.pathspecs();
    let upper = to.unwrap_or("HEAD");
    let pairs = match prev_tag {
        Some(tag) => get_commits_between_paths_with_files_in(workspace_root, tag, upper, paths)
            .with_context(|| {
                format!(
                    "changelog: read git commits between {}..{} for crate '{}'",
                    tag, upper, crate_name
                )
            })?,
        None => {
            log.status(&format!(
                "no previous tag found for crate '{}', using all commits",
                crate_name
            ));
            // With an explicit upper bound and no lower bound, read every
            // ancestor of `<to>` (so commits AFTER it are excluded); otherwise
            // all of HEAD's history.
            match to {
                Some(rev) => get_commits_reachable_paths_with_files_in(workspace_root, rev, paths)
                    .with_context(|| {
                        format!(
                            "changelog: read git commits reachable from {} for crate '{}'",
                            rev, crate_name
                        )
                    })?,
                None => get_all_commits_paths_with_files_in(workspace_root, paths).with_context(
                    || format!("changelog: read all git commits for crate '{}'", crate_name),
                )?,
            }
        }
    };

    let mut all_commit_infos = Vec::new();
    for pair in pairs {
        if !scope.commit_survives_narrow(&pair.files) {
            continue;
        }
        let mut info = parse_commit_message(&pair.commit.message);
        info.hash = pair.commit.short_hash.clone();
        info.full_hash = pair.commit.hash.clone();
        info.author_name = pair.commit.author_name.clone();
        info.author_email = pair.commit.author_email.clone();
        info.co_authors = extract_co_authors(&pair.commit.body);
        let message = format!("{}\n{}", pair.commit.message, pair.commit.body);
        push_with_squashed(&mut all_commit_infos, info, &message, expand_squash_merges);
    }
    Ok(all_commit_infos)
}

pub(crate) fn fetch_git_commits(
    workspace_root: &std::path::Path,
    prev_tag: &Option<String>,
    to: Option<&str>,
    paths: &[String],
    crate_name: &str,
    log: &StageLogger,
    expand_squash_merges: bool,
) -> Result<Vec<CommitInfo>> {
    let upper = to.unwrap_or("HEAD");
    let raw_commits = match prev_tag {
        Some(tag) => {
            get_commits_between_paths_in(workspace_root, tag, upper, paths).with_context(|| {
                format!(
                    "changelog: read git commits between {}..{} for crate '{}'",
                    tag, upper, crate_name
                )
            })?
        }
        None => {
            log.status(&format!(
                "no previous tag found for crate '{}', using all commits",
                crate_name
            ));
            // With an explicit upper bound and no lower bound, read every
            // ancestor of `<to>` (so commits AFTER it are excluded); otherwise
            // all of HEAD's history.
            match to {
                Some(rev) => get_commits_reachable_paths_in(workspace_root, rev, paths)
                    .with_context(|| {
                        format!(
                            "changelog: read git commits reachable from {} for crate '{}'",
                            rev, crate_name
                        )
                    })?,
                None => get_all_commits_paths_in(workspace_root, paths).with_context(|| {
                    format!("changelog: read all git commits for crate '{}'", crate_name)
                })?,
            }
        }
    };

    let mut all_commit_infos = Vec::new();
    for commit in raw_commits {
        let mut info = parse_commit_message(&commit.message);
        info.hash = commit.short_hash.clone();
        info.full_hash = commit.hash.clone();
        info.author_name = commit.author_name.clone();
        info.author_email = commit.author_email.clone();
        // Extract co-authors from the commit body (trailers).
        info.co_authors = extract_co_authors(&commit.body);
        let message = format!("{}\n{}", commit.message, commit.body);
        push_with_squashed(&mut all_commit_infos, info, &message, expand_squash_merges);
    }
    Ok(all_commit_infos)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anodizer_core::log::{StageLogger, Verbosity};
    use anodizer_core::test_helpers::CwdGuard;
    use std::process::Command;

    fn git(dir: &std::path::Path, args: &[&str]) {
        let ok = anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.args(args).current_dir(dir);
                cmd
            },
            "git",
        )
        .status
        .success();
        assert!(ok, "git {args:?} failed");
    }

    // m1: the non-narrowed git fetch must run against the discovered
    // workspace_root, not the process cwd — so an off-root caller (cwd ≠ repo)
    // still reads the repo's commits.
    #[test]
    #[serial_test::serial(cwd)]
    fn fetch_git_commits_uses_workspace_root_not_cwd() {
        let repo = tempfile::tempdir().expect("repo tempdir");
        let repo_path = repo.path();
        git(repo_path, &["init", "-q"]);
        git(repo_path, &["config", "user.email", "test@example.com"]);
        git(repo_path, &["config", "user.name", "Test"]);
        std::fs::write(repo_path.join("a.txt"), "seed").expect("write seed");
        git(repo_path, &["add", "."]);
        git(repo_path, &["commit", "-q", "-m", "feat: only-in-repo"]);

        // Point the process cwd at a DIFFERENT empty dir (not a git repo).
        let elsewhere = tempfile::tempdir().expect("cwd tempdir");
        let _cwd = CwdGuard::new(elsewhere.path()).expect("cwd guard");

        let log = StageLogger::new("changelog", Verbosity::Quiet);
        let commits = fetch_git_commits(repo_path, &None, None, &[], "demo", &log, false)
            .expect("fetch reads the workspace_root repo despite a foreign cwd");
        assert!(
            commits
                .iter()
                .any(|c| c.raw_message.contains("only-in-repo")),
            "the workspace_root repo's commit is returned: {commits:?}"
        );
    }

    /// The touched-file read keeps a non-ASCII file name as written, so the
    /// `changelog.paths` intersect can match it.
    #[test]
    fn touched_file_names_are_read_unquoted() {
        let repo = tempfile::tempdir().expect("repo tempdir");
        let repo_path = repo.path();
        git(repo_path, &["init", "-q"]);
        git(repo_path, &["config", "user.email", "test@example.com"]);
        git(repo_path, &["config", "user.name", "Test"]);
        git(repo_path, &["config", "core.quotePath", "true"]);
        std::fs::create_dir_all(repo_path.join("docs")).unwrap();
        std::fs::write(repo_path.join("docs/caf\u{e9}.md"), "seed").unwrap();
        git(repo_path, &["add", "."]);
        git(repo_path, &["commit", "-q", "-m", "docs: accent"]);

        let pairs =
            fetch_git_commits_with_files_in(repo_path, None, None, &[]).expect("fetch with files");
        assert_eq!(pairs.len(), 1, "{pairs:?}");
        assert_eq!(pairs[0].files, vec!["docs/caf\u{e9}.md".to_string()]);
    }

    #[test]
    fn a_squash_merged_pull_request_yields_one_entry_per_squashed_commit_under_the_knob() {
        let repo = tempfile::tempdir().expect("repo tempdir");
        let repo_path = repo.path();
        git(repo_path, &["init", "-q"]);
        git(repo_path, &["config", "user.email", "test@example.com"]);
        git(repo_path, &["config", "user.name", "Test"]);
        std::fs::create_dir_all(repo_path.join("crates/a")).unwrap();
        std::fs::write(repo_path.join("crates/a/lib.rs"), "seed").unwrap();
        git(repo_path, &["add", "."]);
        git(
            repo_path,
            &[
                "commit",
                "-q",
                "-m",
                "feat: squashed PR (#40)\n\n* fix(dmg): size the image (#41)\n* feat: add --json (#42)\n- a prose bullet\n\nCo-Authored-By: Pair <pair@example.com>",
            ],
        );

        let log = StageLogger::new("changelog", Verbosity::Quiet);
        let off = fetch_git_commits(repo_path, &None, None, &[], "demo", &log, false).unwrap();
        assert_eq!(
            off.iter()
                .map(|c| c.description.as_str())
                .collect::<Vec<_>>(),
            vec!["squashed PR (#40)"],
            "without the knob the merge commit is one entry"
        );

        let plain = fetch_git_commits(repo_path, &None, None, &[], "demo", &log, true).unwrap();
        let kinds: Vec<(&str, &str)> = plain
            .iter()
            .map(|c| (c.kind.as_str(), c.description.as_str()))
            .collect();
        assert_eq!(
            kinds,
            vec![
                ("feat", "squashed PR (#40)"),
                ("fix", "size the image (#41)"),
                ("feat", "add --json (#42)"),
            ]
        );
        assert!(plain.iter().all(|c| c.hash == plain[0].hash));
        assert_eq!(
            plain[0].co_authors.len(),
            1,
            "the parent keeps its trailers"
        );
        assert!(plain[1].co_authors.is_empty());

        let scope = anodizer_core::changelog_scope::ChangelogScope {
            dirs: vec!["crates".to_string()],
            narrow: Some(vec!["crates/a/**".to_string()]),
        };
        let narrowed =
            fetch_git_commits_narrowed(repo_path, &None, None, &scope, "a", &log, true).unwrap();
        assert_eq!(
            narrowed.len(),
            3,
            "every squashed entry carries the commit's files: {narrowed:?}"
        );
    }
}
