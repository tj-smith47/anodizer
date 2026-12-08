use crate::run::RecordedCommand as _;
use anyhow::{Result, bail};
use std::path::Path;
use std::process::Command;

mod commits;
mod conventional;
mod detect;
mod gh_cli;
mod github_api;
mod github_probe;
mod mailmap;
mod remote;
mod semver;
mod slug;
mod snapshot_sde;
mod status;
mod tags;
mod tree_guard;
pub mod worktree;

#[cfg(test)]
mod pathspec_tests;
#[cfg(test)]
mod tests;

pub use commits::{
    CHANGELOG_PROVENANCE_PREFIX, COMMIT_RECORD_FORMAT, Commit, CommitWithFiles, CommitterIdentity,
    PathState, RELEASE_COMMIT_PREFIX, ReleaseMessage, SHORT_COMMIT_LEN, branches_containing_sha_in,
    changelog_regenerated_marker, changelog_regenerated_recorded_in, commit_subject_in,
    commits_between_in, commits_with_subjects_in, count_commits_since_last_tag_in,
    get_all_commits_in, get_all_commits_paths_in, get_all_commits_paths_with_files_in,
    get_commit_messages_between_in, get_commit_messages_between_path_in, get_commits_between_in,
    get_commits_between_paths_in, get_commits_between_paths_with_files_in,
    get_commits_reachable_paths_in, get_commits_reachable_paths_with_files_in,
    get_current_branch_in, get_current_branch_in_with_env, get_head_commit_in,
    get_last_commit_messages_in, get_last_commit_messages_path_in, get_short_commit_in,
    has_changes_since_in, has_commits_since_tag_in, head_commit_hash_in, is_branchlike,
    messages_with_squashed, parse_commit_output, parse_commit_output_with_files, path_state_in,
    paths_changed_since_tag_in, push_branch_in, release_bump_subject, release_bump_subject_prefix,
    release_bump_summary, reset_hard_in, resolve_rollback_identity, rev_parse_in,
    rev_verify_commit_in, revert_commit_in, short_commit_str, squashed_subjects,
    stage_and_commit_in,
};
pub use conventional::{ConventionalLevel, classify_commit};
pub use detect::{
    CommitTime, GitInfo, TagSource, detect_git_info_in, head_commit_time_in,
    head_commit_timestamp_in,
};
pub use gh_cli::{
    GhCli, GhProgram, gh_command, gh_host_for_api, gh_host_is_enterprise, gh_token_vars,
};
pub use github_api::{
    GH_API_TIMEOUT, GITHUB_TOKEN_ENV_LADDER, GitHubHttpStatus, REPOSITORY_TOKEN_ORDER,
    commit_author_login, commit_author_login_with_binary, create_tag_via_github_api_in,
    credential_fingerprint, draft_listing_fingerprint, gh_api_delete_with_binary, gh_api_get,
    gh_api_get_paginated, gh_api_get_paginated_with_binary, gh_api_get_with_binary,
    gh_api_get_with_binary_with_env, gh_holds_a_login, gh_list_releases_with_binary,
    gh_stderr_status, github_http_status, github_token_env_hint, non_blank_token, render_secret,
    resolve_github_token, resolve_github_token_with_env, rollback_token_remedy,
};
pub use github_probe::{
    GithubRepoProbe, REPO_PROBE_TIMEOUT, RepoAccessOutcomes, RepoProbe, github_repo_probe,
    github_repo_push_check, indeterminate_check, is_rate_limit_signature,
    is_secondary_rate_limit_signature, probe_to_push_check, repo_probe, response_is_rate_limited,
};
pub use mailmap::canonical_author_email_in;
// The owner/repo detectors are intentionally NOT re-exported publicly: the
// only public path to a repository identity is a `slug::resolve_*` function,
// which applies the config-override -> remote precedence in one place. See
// `slug.rs`. `detect_remote_web_base_in` stays public — it is the dedicated
// host-preserving web-base resolver (changelog compare footers) and has no
// owner/name duplication to funnel.
pub use remote::{
    ReleaseRemote, ReleaseRepository, detect_origin_remote_host_in, detect_remote_web_base_in,
    has_remote_in, parse_remote_web_base, release_remote_choice_in, release_remote_in, remote_host,
    remote_identity, remote_names_in,
};
pub use semver::{
    SemVer, cmp_tag_versions, normalized_version, parse_semver, parse_semver_tag, split_tag_family,
    version_from_tag,
};
pub use slug::{RepoSlug, resolve_github_slug_in, resolve_repo_slug_in};
pub use snapshot_sde::{resolve_snapshot_sde, resolve_snapshot_sde_with_env};
pub use status::{
    check_git_available, git_status_porcelain_in, git_status_porcelain_result_in, is_git_dirty_in,
    is_git_repo_in, is_repository_top_in, is_shallow_clone_in, list_tracked_files_in,
    local_git_user_email_in, local_git_user_name_in, missing_commit_identity_in,
};
pub(crate) use tags::per_crate_tag_family_template;
pub use tags::{
    AtomicPushSpec, FamilyTag, RemoteTags, RepositoryUnreadable, TagPosition, compose_prefix,
    create_and_push_tag_in, create_tag_local_only, delete_local_tag_in, delete_remote_tag_in,
    excluded_sibling_prefixes, extract_tag_prefix, family_tag_version, family_tag_versions_among,
    family_tag_versions_in, fetch_listed_tags, filter_ignored_tags, find_family_tag_at_head_in,
    find_latest_tag_matching_among_in, find_latest_tag_matching_in,
    find_latest_tag_matching_with_prefix_in, find_previous_tag_in, find_previous_tag_in_family_in,
    find_previous_tag_with_prefix_in, first_report_of, get_all_semver_tags_in,
    get_branch_semver_tags_in, get_first_commit_in, get_tags_at_head_in, get_tags_at_sha_in,
    has_version_placeholder, head_is_at_tag, holds_commit_in, is_nightly_tag,
    list_remote_tag_names_in, list_tags_with_prefix, per_crate_tag_prefix, prefix_tag_template,
    push_branch_and_tags_atomic_in, read_listed_tag_in, render_ignore_patterns, semver_tags_among,
    strip_monorepo_prefix, tag_family_glob, tag_family_prefix, tag_in_family,
    tag_in_family_excluding_siblings, tag_points_at_head_in, tag_position_in, tag_rev_in,
};
pub use tree_guard::{
    EditState, ForeignEdit, PutBack, TreeGuard, edits_the_run_did_not_make, planning,
    put_back_open_writebacks, record_before_write, record_written, uncommitted_edits_refusal,
    write_recorded, write_recorded_with,
};
pub use worktree::Worktree;

/// Config override that keeps a listing subcommand's stdout one record per
/// line.
///
/// `column.ui = always` (or the more specific `column.tag`) in a user's
/// `~/.gitconfig` makes `git tag` pad its output into columns even when
/// stdout is a pipe, so two tags on one commit arrive as
/// `"v1.0.0      v1.0.0-rc1"` on a single line and an annotated tag's
/// `--format=%(contents)` body is flattened into padded columns. `-c` is
/// applied after all config files, so it overrides a repository-level
/// `column.tag` too. [`git_command`] passes it on every spawn.
pub(crate) const COLUMN_UI_NEVER: [&str; 2] = ["-c", "column.ui=never"];

/// Config override that keeps escape codes out of git's output.
///
/// `color.ui = always` in a user's config colours `git log`, `git status`
/// and `git branch` output even when stdout is a pipe, which puts escape
/// sequences into text a caller parses. [`git_command`] passes it on every
/// spawn.
pub(crate) const COLOR_UI_NEVER: [&str; 2] = ["-c", "color.ui=never"];

/// A `git` command with the settings every spawn in this workspace needs.
///
/// Every production git spawn is built here, so a setting each one needs is
/// written once. The command carries:
///
/// - `-c column.ui=never` and `-c color.ui=never` ahead of the caller's own
///   arguments, so a user's `column.ui = always` or `color.ui = always`
///   cannot reshape output a caller parses;
/// - `GIT_TERMINAL_PROMPT=0`, so git exits with an error when an `https`
///   remote asks for a credential that no helper supplies, which keeps an
///   unattended host from hanging;
/// - `LC_ALL=C`, so git's messages stay in English and the substring
///   matches callers make on stderr (`not found`, `remote ref does not
///   exist`, `unknown revision`) hold under any locale.
///
/// Both variables are set in the environment git hands to every process it
/// starts: the `ssh` named by `GIT_SSH_COMMAND` or `core.sshCommand`, a
/// credential helper, and `gpg` when a commit or tag is signed.
///
/// The caller adds its subcommand and anything particular to the call
/// (`-C <dir>`, a per-call `-c`, `GIT_SSH_COMMAND`, an author identity) on
/// top; an `.env(…)` the caller sets for one of the variables above replaces
/// the value set here.
///
/// ```no_run
/// use anodizer_core::run::RecordedCommand as _;
///
/// let out = anodizer_core::git::git_command()
///     .args(["rev-parse", "--show-toplevel"])
///     .recorded_output()?;
/// # Ok::<(), std::io::Error>(())
/// ```
pub fn git_command() -> Command {
    let mut cmd = Command::new("git");
    cmd.args(COLUMN_UI_NEVER)
        .args(COLOR_UI_NEVER)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        // An inherited `GIT_LITERAL_PATHSPECS=1` would read the `:(literal)`
        // prefix of every [`literal_pathspec`] as part of the file name.
        .env_remove("GIT_LITERAL_PATHSPECS");
    cmd
}

/// `path` as a git pathspec naming exactly that path: `[`, `*` and `?` in a
/// name (`app/[locale]/version.txt`) are read as themselves, never as a glob
/// that also matches a sibling (`app/l/version.txt`). Every path anodizer
/// hands to a command that reads pathspecs (`add`, `commit`, `diff`, `log`,
/// `ls-files`, `rm`) goes through it, after `--`. `update-index`,
/// `hash-object` and `check-attr` read paths and take the path as it is;
/// `check-ignore` reads pathspec magic but refuses `:(literal)`, so its
/// path goes through [`magic_free_path`].
///
/// ```
/// assert_eq!(
///     anodizer_core::git::literal_pathspec("app/[locale]/version.txt"),
///     ":(literal)app/[locale]/version.txt"
/// );
/// ```
pub fn literal_pathspec(path: impl AsRef<str>) -> String {
    let path = path.as_ref();
    // An empty path stays empty so git refuses it as it always has; with
    // the magic prefix it would name the whole tree.
    if path.is_empty() {
        return String::new();
    }
    format!("{LITERAL_MAGIC}{path}")
}

/// `path` as a command that reads pathspec magic but refuses `:(literal)`
/// (`check-ignore`) must be handed it: a relative path is prefixed `./`, so
/// a name that starts with `:` (`:v.md`) is read as that file instead of as
/// magic naming `v.md`. Such a command reads no glob, so `[`, `*` and `?`
/// already stand for themselves. An empty path, and one that starts at a
/// root or a Windows drive, is returned as it is.
///
/// ```
/// assert_eq!(anodizer_core::git::magic_free_path(":v.md"), "./:v.md");
/// assert_eq!(anodizer_core::git::magic_free_path("/abs/:v.md"), "/abs/:v.md");
/// ```
pub fn magic_free_path(path: impl AsRef<str>) -> String {
    let path = path.as_ref();
    let as_path = std::path::Path::new(path);
    // `is_absolute` is false on Windows for `/abs/x` (a root with no drive)
    // and for `C:x` (a drive with no root); neither can start with `:`, and
    // `./` in front of either names another file.
    let rooted = as_path.has_root()
        || matches!(
            as_path.components().next(),
            Some(std::path::Component::Prefix(_))
        );
    if path.is_empty() || rooted || path.starts_with("./") {
        return path.to_string();
    }
    format!("./{path}")
}

/// `args` as a message shows a git command: each argument as the operator
/// wrote the path, without the `:(literal)` prefix [`literal_pathspec`]
/// puts on it.
///
/// ```
/// let spec = anodizer_core::git::literal_pathspec("Cargo.toml");
/// assert_eq!(anodizer_core::git::shown_git_args(&["add", "--", &spec]), "add -- Cargo.toml");
/// ```
pub fn shown_git_args(args: &[&str]) -> String {
    args.iter()
        .map(|a| a.strip_prefix(LITERAL_MAGIC).unwrap_or(a))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Text git wrote (its stderr or stdout) as a message shows it: git
/// quotes a pathspec it could not match as it was handed, so each literal
/// pathspec among `args`, the arguments the run handed git, is shown as the
/// path [`literal_pathspec`] made it from. Any other `:(literal)` in the
/// text, a hook's own words say, is kept.
///
/// ```
/// let spec = anodizer_core::git::literal_pathspec("crates/[a]");
/// let err = "fatal: pathspec ':(literal)crates/[a]' did not match any files";
/// assert_eq!(
///     anodizer_core::git::shown_git_text(err, &["add", "--", &spec]),
///     "fatal: pathspec 'crates/[a]' did not match any files"
/// );
/// let hook = "hook :(literal)x on stderr";
/// assert_eq!(anodizer_core::git::shown_git_text(hook, &["add", "--", &spec]), hook);
/// ```
pub fn shown_git_text<A: AsRef<str>>(text: &str, args: &[A]) -> String {
    let mut shown = text.to_string();
    for arg in args {
        let arg = arg.as_ref();
        if let Some(path) = arg.strip_prefix(LITERAL_MAGIC).filter(|p| !p.is_empty()) {
            shown = shown.replace(arg, path);
        }
    }
    shown
}

/// The pathspec magic that makes git read a path as written.
const LITERAL_MAGIC: &str = ":(literal)";

/// [`git_command`] with its working directory set to `dir`.
///
/// ```no_run
/// use anodizer_core::run::RecordedCommand as _;
///
/// let out = anodizer_core::git::git_command_in(std::path::Path::new("."))
///     .args(["status", "--porcelain"])
///     .recorded_output()?;
/// # Ok::<(), std::io::Error>(())
/// ```
pub fn git_command_in(dir: &Path) -> Command {
    let mut cmd = git_command();
    cmd.current_dir(dir);
    cmd
}

/// How long one `git push` may take before it is ended with its whole
/// process tree. A push sends objects over the network, so it has no natural
/// deadline; ten minutes is far past what a tag or a release branch takes and
/// well under a hosted runner's job limit. `anodizer tag` and `tag rollback`,
/// which push, take no `--timeout` of their own.
pub const GIT_PUSH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

/// How long one git read of a remote (`fetch`, `pull`, `clone`,
/// `ls-remote`) may take before it is ended with its whole process tree.
pub const GIT_REMOTE_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// How long a rehearsal (a dry run, a snapshot, a nightly) waits for a
/// remote's `ls-remote --tags` listing before it reads the clone's own tags,
/// so an offline machine does not hold a preview for minutes.
pub const GIT_REHEARSAL_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The time limit for a git command that talks to a remote, read from its
/// subcommand, or `None` for one that works on the checkout alone.
/// `ls-remote --get-url` prints the configured URL and talks to nothing.
fn remote_timeout(args: &[&str]) -> Option<std::time::Duration> {
    let mut words = args.iter().skip_while(|a| a.starts_with('-'));
    match *words.next()? {
        "push" => Some(GIT_PUSH_TIMEOUT),
        "fetch" | "pull" | "clone" => Some(GIT_REMOTE_READ_TIMEOUT),
        "ls-remote" if !args.contains(&"--get-url") => Some(GIT_REMOTE_READ_TIMEOUT),
        _ => None,
    }
}

/// Run `git <args>` in `cwd` and return its raw output, a non-zero exit
/// included. A command that talks to a remote runs under its time limit
/// ([`GIT_PUSH_TIMEOUT`], [`GIT_REMOTE_READ_TIMEOUT`]) and is ended with its
/// whole process tree past it, except while anodizer holds the terminal
/// foreground: there ssh may ask for a key's passphrase, a child in a process
/// group of its own would be stopped reading it, and the operator is there to
/// end it.
pub(crate) fn git_capture_in(cwd: &Path, args: &[&str]) -> Result<std::process::Output> {
    git_capture_limited(cwd, args, remote_timeout(args), &[])
}

fn git_capture_limited(
    cwd: &Path,
    args: &[&str],
    limit: Option<std::time::Duration>,
    envs: &[(&str, &str)],
) -> Result<std::process::Output> {
    let mut cmd = git_command_in(cwd);
    cmd.args(args);
    cmd.envs(envs.iter().copied());
    match limit {
        Some(limit) if crate::run::ToolLimit::bounds_a_terminal_prompt() => {
            cmd.stdin(std::process::Stdio::null());
            let quiet = crate::log::StageLogger::new("git remote", crate::log::Verbosity::Quiet)
                .with_child_env(&cmd);
            let shown = format!("git {}", shown_git_args(args));
            crate::run::run_capture_timeout(&mut cmd, &quiet, &shown, limit).map_err(|e| {
                if crate::run::ToolLimit::ci_bounds_a_held_prompt() {
                    e.context(format!("{shown} {}", crate::run::CI_PROMPT_NOTE))
                } else {
                    e
                }
            })
        }
        _ => Ok(cmd.recorded_output()?),
    }
}

/// Run `git` in `cwd` and return stdout, trimmed.
///
/// Shared low-level git invocation wrapper. Path-taking so callers
/// that don't own the process cwd — notably tests against a `tempfile::tempdir()`
/// fixture repo — can drive git without mutating the process-wide cwd
/// (which would race every other parallel test). Every reader in the sibling
/// submodules takes the repository root from its caller, so none reads the
/// process cwd on its own.
///
/// On non-zero exit the stderr is passed through
/// [`crate::redact::redact_process_env`] before interpolation, so any
/// token-bearing remote URL git might echo (e.g.
/// `https://ghp_xxx@github.com/...` produced by an `extraHeader` config
/// leak) is scrubbed in the bail message.
pub(crate) fn git_output_in(cwd: &Path, args: &[&str]) -> Result<String> {
    git_stdout(git_capture_in(cwd, args)?, args)
}

/// [`git_output_in`] for a remote read under `limit` instead of its
/// subcommand's own, with `envs` set on git.
pub(crate) fn git_output_limited_in(
    cwd: &Path,
    args: &[&str],
    limit: std::time::Duration,
    envs: &[(&str, &str)],
) -> Result<String> {
    git_stdout(git_capture_limited(cwd, args, Some(limit), envs)?, args)
}

/// Git's trimmed stdout, or an error quoting its stderr (else its stdout).
fn git_stdout(output: std::process::Output, args: &[&str]) -> Result<String> {
    if !output.status.success() {
        let stderr_raw = shown_git_text(&String::from_utf8_lossy(&output.stderr), args);
        let stderr_trim = stderr_raw.trim();
        // Some git failure paths print only on stdout (notably `git commit`
        // with "nothing to commit, working tree clean"). When stderr is
        // empty, fall back to stdout so the bail message is diagnostic
        // instead of `failed: ` with no further detail.
        let detail = if stderr_trim.is_empty() {
            shown_git_text(String::from_utf8_lossy(&output.stdout).trim(), args)
        } else {
            stderr_trim.to_string()
        };
        let raw = format!("git {} failed: {}", shown_git_args(args), detail);
        bail!("{}", crate::redact::redact_process_env(&raw));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}
