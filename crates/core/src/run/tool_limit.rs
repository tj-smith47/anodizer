//! The wall-clock bound on one run of a tool that works on an artifact: a
//! compressor, a packager, a signer or a scanner.
//!
//! Such a tool has no natural deadline. `upx --brute` on a 50 MB binary runs
//! for more than 1000 s where `--best --lzma` takes 37.7 s, and a step that
//! holds the CPU until a hosted runner's job limit can get the account's
//! GitHub Actions disabled. [`ToolLimit`] runs the tool under the timeout
//! helpers of this module, which end the whole process tree at the deadline,
//! and turns the timeout into one line naming the tool, the artifact, the
//! limit and the config key that raises it.

use std::process::{Command, Output};
use std::time::Duration;

use anyhow::Result;

use crate::config::HumanDuration;
use crate::log::StageLogger;

use super::exec::{capture_with_stdin_timeout, run_capture_timeout, run_checked_timeout};

/// The error a tool run that outlived its [`ToolLimit`] fails with. Its text
/// is [`ToolLimit::timeout_message`]. A caller that retries a failed run asks
/// [`is_tool_timeout`] first: the same work under the same limit would be
/// killed again, so a timeout is final.
#[derive(Debug)]
pub struct ToolTimedOut(String);

impl std::fmt::Display for ToolTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ToolTimedOut {}

/// Whether `e`, or any cause in its chain, is a [`ToolTimedOut`].
#[must_use]
pub fn is_tool_timeout(e: &anyhow::Error) -> bool {
    e.chain().any(|link| link.is::<ToolTimedOut>())
}

/// The limit one tool run is held to, and the names its timeout error prints.
#[derive(Debug, Clone)]
pub struct ToolLimit {
    tool: String,
    key: String,
    limit: Duration,
    prompt_note: bool,
}

/// The clause a kill line ends with when the run holds the terminal and the
/// limit applied only because `CI` is set, so the operator at that terminal
/// learns why a run that could have waited for them was ended. A hook or
/// signer killed there need not have been reading the terminal, so the
/// clause names the limit, not a prompt.
pub const CI_PROMPT_NOTE: &str = "(CI is set, so the limit applies at a terminal too)";

/// Whether a terminal prompt is bounded, given the `CI` variable and whether
/// anodizer holds the terminal foreground.
fn bounds_a_prompt_given(ci: bool, holds_foreground: bool) -> bool {
    ci || !holds_foreground
}

/// Whether a bounded prompt is bounded only because `CI` is set.
fn bounded_only_by_ci(ci: bool, holds_foreground: bool) -> bool {
    ci && holds_foreground
}

impl ToolLimit {
    /// The limit for `tool`: the entry's `timeout:` when it set one, else
    /// `default`. `key` is the config key that raises it (`upx[0].timeout`).
    pub fn new(
        tool: impl Into<String>,
        key: impl Into<String>,
        configured: Option<&HumanDuration>,
        default: Duration,
    ) -> Self {
        Self {
            tool: tool.into(),
            key: key.into(),
            limit: configured.map_or(default, HumanDuration::duration),
            prompt_note: false,
        }
    }

    /// The same limit for a tool that can prompt on the terminal: its kill
    /// line ends with [`CI_PROMPT_NOTE`] when the prompt is bounded only
    /// because `CI` is set while anodizer holds the terminal foreground.
    #[must_use]
    pub fn at_a_terminal_prompt(self) -> Self {
        Self {
            prompt_note: Self::ci_bounds_a_held_prompt(),
            ..self
        }
    }

    /// Whether a terminal prompt is bounded only because `CI` is set: the run
    /// holds the terminal foreground, where a prompt is otherwise waited for.
    pub fn ci_bounds_a_held_prompt() -> bool {
        #[cfg(unix)]
        let holds_foreground = super::untimed::holds_terminal_foreground();
        #[cfg(not(unix))]
        let holds_foreground = false;
        bounded_only_by_ci(crate::env_source::runs_under_ci(), holds_foreground)
    }

    /// Whether a tool that can prompt on the terminal (a signer asking for a
    /// passphrase) runs under the limit. It does not while anodizer holds the
    /// terminal foreground: a timed child runs in a process group of its own,
    /// and a terminal read from outside the foreground group stops it, so the
    /// prompt would hang until the kill. A run with `CI` set to any value
    /// that is not blank, `false` or `0` is always bounded, even when its runner was started
    /// from a terminal and left anodizer in that terminal's foreground group, since nobody
    /// answers a prompt there.
    pub fn bounds_a_terminal_prompt() -> bool {
        #[cfg(unix)]
        let holds_foreground = super::untimed::holds_terminal_foreground();
        #[cfg(not(unix))]
        let holds_foreground = false;
        bounds_a_prompt_given(crate::env_source::runs_under_ci(), holds_foreground)
    }

    /// The same limit and key for another tool of the same entry (a packager
    /// that runs `mkbom`, then `xar`).
    pub fn for_tool(&self, tool: impl Into<String>) -> Self {
        Self {
            tool: tool.into(),
            ..self.clone()
        }
    }

    /// The limit the tool is held to.
    pub fn limit(&self) -> Duration {
        self.limit
    }

    /// Run `cmd` and return its output whatever its exit status, so the caller
    /// classifies a failure itself. `what` names the work (`compressing
    /// dist/app`) in the timeout error and in the context of any other failure.
    pub fn capture(&self, cmd: &mut Command, log: &StageLogger, what: &str) -> Result<Output> {
        let run = run_capture_timeout(cmd, log, &self.tool, self.limit);
        self.name_the_timeout(run, what)
    }

    /// [`ToolLimit::capture`] with `stdin` written to the child.
    pub fn capture_with_stdin(
        &self,
        cmd: &mut Command,
        stdin: &[u8],
        log: &StageLogger,
        what: &str,
    ) -> Result<Output> {
        let run = capture_with_stdin_timeout(cmd, stdin, log, &self.tool, self.limit);
        self.name_the_timeout(run, what)
    }

    /// Run `cmd` and fail on a non-zero exit, as `run_checked` does.
    pub fn checked(&self, cmd: &mut Command, log: &StageLogger, what: &str) -> Result<Output> {
        let run = run_checked_timeout(cmd, log, &self.tool, self.limit);
        self.name_the_timeout(run, what)
    }

    /// [`ToolLimit::checked`] for a tool whose name already says what it
    /// runs (a hook's command): a failure that is not a timeout is returned
    /// as the run helper made it, one line naming the tool and its exit.
    pub fn checked_as_is(
        &self,
        cmd: &mut Command,
        log: &StageLogger,
        what: &str,
    ) -> Result<Output> {
        run_checked_timeout(cmd, log, &self.tool, self.limit)
            .map_err(|e| self.timeout_or(e, what, |e| e))
    }

    /// Hand a captured `output` to the logger's failure check without
    /// printing its streams twice: under `-v` the capture already printed them.
    pub fn check_output(&self, log: &StageLogger, output: Output) -> Result<Output> {
        if log.is_verbose() {
            log.check_output_streamed(output, &self.tool)
        } else {
            log.check_output(output, &self.tool)
        }
    }

    /// The one-line error a run that outlived the limit fails with.
    pub fn timeout_message(&self, what: &str) -> String {
        let line = format!(
            "{tool}: {what} did not finish within {limit} and was killed; raise {key} if it \
             needs longer (a step that holds the CPU until the job's time limit can get the \
             account's GitHub Actions disabled)",
            tool = self.tool,
            limit = crate::text::duration_text(self.limit),
            key = self.key,
        );
        if self.prompt_note {
            format!("{line} {CI_PROMPT_NOTE}")
        } else {
            line
        }
    }

    fn name_the_timeout(&self, run: Result<Output>, what: &str) -> Result<Output> {
        run.map_err(|e| self.timeout_or(e, what, |e| e.context(format!("{}: {what}", self.tool))))
    }

    /// The timeout error when `e` is a run killed at the limit, else `other(e)`.
    fn timeout_or(
        &self,
        e: anyhow::Error,
        what: &str,
        other: impl FnOnce(anyhow::Error) -> anyhow::Error,
    ) -> anyhow::Error {
        let timed_out = crate::retry::error_links(e.as_ref()).any(|link| {
            link.downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::TimedOut)
        });
        if timed_out {
            anyhow::Error::new(ToolTimedOut(self.timeout_message(what)))
        } else {
            other(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::Verbosity;
    use crate::test_helpers::fake_tool::FakeToolDir;
    use std::time::Instant;

    fn limit_of(tool: &str, limit: Duration) -> ToolLimit {
        ToolLimit::new(
            tool,
            "upx[0].timeout",
            Some(&HumanDuration(limit)),
            Duration::MAX,
        )
    }

    #[test]
    fn a_ci_run_bounds_a_prompt_even_when_it_holds_the_terminal_foreground() {
        for ci in ["true", "TRUE", "1", "yes", " true ", "woodpecker"] {
            let ci_run = crate::env_source::is_ci_value(Some(ci));
            assert!(bounds_a_prompt_given(ci_run, true), "CI={ci:?}");
        }
        for ci in [None, Some(""), Some("  "), Some("false"), Some("0")] {
            let ci_run = crate::env_source::is_ci_value(ci);
            assert!(!bounds_a_prompt_given(ci_run, true), "CI={ci:?}");
            assert!(bounds_a_prompt_given(ci_run, false), "CI={ci:?}");
        }
    }

    #[test]
    fn a_prompt_bounded_only_by_ci_says_so_in_its_kill_line() {
        assert!(bounded_only_by_ci(true, true));
        for (ci, holds) in [(true, false), (false, true), (false, false)] {
            assert!(!bounded_only_by_ci(ci, holds), "ci={ci} holds={holds}");
        }
        let plain = limit_of("cosign", Duration::from_secs(5));
        let noted = ToolLimit {
            prompt_note: true,
            ..plain.clone()
        };
        assert_eq!(
            noted.timeout_message("signing dist/app"),
            "cosign: signing dist/app did not finish within 5s and was killed; raise \
             upx[0].timeout if it needs longer (a step that holds the CPU until the job's \
             time limit can get the account's GitHub Actions disabled) (CI is set, so the \
             limit applies at a terminal too)"
        );
        assert!(!plain.timeout_message("x").contains(CI_PROMPT_NOTE));
    }

    #[test]
    fn a_configured_timeout_wins_and_an_unset_one_takes_the_default() {
        let default = Duration::from_secs(600);
        assert_eq!(ToolLimit::new("upx", "k", None, default).limit(), default);
        assert_eq!(
            limit_of("upx", Duration::from_secs(5)).limit(),
            Duration::from_secs(5)
        );
    }

    #[test]
    fn another_tool_of_the_entry_keeps_the_key_and_the_limit() {
        let xar = limit_of("pkgbuild", Duration::from_secs(5)).for_tool("xar");
        assert_eq!(xar.limit(), Duration::from_secs(5));
        assert!(
            xar.timeout_message("x")
                .starts_with("xar: x did not finish within 5s")
        );
        assert!(xar.timeout_message("x").contains("raise upx[0].timeout"));
    }

    // Run on every host: the stub is a `sh` script on Unix and a `.cmd` file
    // run by `cmd.exe` on Windows.
    #[test]
    fn a_tool_past_its_limit_is_ended_and_the_error_names_tool_work_limit_and_key() {
        let tools = FakeToolDir::new();
        tools.tool("slow").sleeps(30).install();
        let limit = limit_of("slow", Duration::from_millis(500));
        let (log, _cap) = StageLogger::with_capture("upx", Verbosity::Normal);
        for run in 0..3 {
            let mut cmd = std::process::Command::new(tools.tool_path("slow"));
            let started = Instant::now();
            let err = match run {
                0 => limit.checked(&mut cmd, &log, "compressing dist/app"),
                1 => limit.capture(&mut cmd, &log, "compressing dist/app"),
                _ => limit.capture_with_stdin(&mut cmd, b"data", &log, "compressing dist/app"),
            }
            .expect_err("the stub outlives the limit");
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "the 30 s stub was not ended at the limit: {:?}",
                started.elapsed()
            );
            assert_eq!(
                format!("{err:#}"),
                "slow: compressing dist/app did not finish within 500ms and was killed; raise \
                 upx[0].timeout if it needs longer (a step that holds the CPU until the job's \
                 time limit can get the account's GitHub Actions disabled)"
            );
        }
    }

    /// A tool that exits non-zero inside its limit fails with the work named
    /// over the run helper's line, and through `checked_as_is` with that line
    /// alone.
    #[test]
    fn a_tool_that_fails_inside_its_limit_keeps_the_run_helpers_message() {
        let tools = FakeToolDir::new();
        tools.tool("broken").stderr("boom").exit(3).install();
        let limit = limit_of("broken", Duration::from_secs(60));
        let (log, _cap) = StageLogger::with_capture("upx", Verbosity::Normal);
        let mut cmd = std::process::Command::new(tools.tool_path("broken"));
        let err = limit
            .checked(&mut cmd, &log, "compressing dist/app")
            .expect_err("the stub exits 3");
        assert_eq!(
            format!("{err:#}"),
            "broken: compressing dist/app: broken failed (exit 3); stderr: boom"
        );
        assert!(!is_tool_timeout(&err));
        let mut cmd = std::process::Command::new(tools.tool_path("broken"));
        let err = limit
            .checked_as_is(&mut cmd, &log, "compressing dist/app")
            .expect_err("the stub exits 3");
        assert_eq!(format!("{err:#}"), "broken failed (exit 3); stderr: boom");
        assert!(!is_tool_timeout(&err));
    }

    #[test]
    fn a_tool_inside_its_limit_runs_with_its_args_unchanged() {
        let tools = FakeToolDir::new();
        tools.tool("quick").stdout("done").install();
        let limit = limit_of("quick", Duration::from_secs(60));
        let (log, _cap) = StageLogger::with_capture("upx", Verbosity::Normal);
        let mut cmd = std::process::Command::new(tools.tool_path("quick"));
        cmd.args(["--best", "--lzma", "dist/app"]);
        let out = limit
            .checked(&mut cmd, &log, "compressing dist/app")
            .expect("a quick tool passes");
        assert!(out.status.success());
        assert_eq!(
            tools.calls("quick"),
            vec![vec![
                "--best".to_string(),
                "--lzma".to_string(),
                "dist/app".to_string()
            ]]
        );
    }

    #[test]
    fn a_tool_that_cannot_start_is_named_with_its_work() {
        let dir = tempfile::tempdir().unwrap();
        let limit = limit_of("ghost", Duration::from_secs(60));
        let (log, _cap) = StageLogger::with_capture("upx", Verbosity::Normal);
        let mut cmd = std::process::Command::new(dir.path().join("no-such-tool"));
        let err = limit
            .capture(&mut cmd, &log, "compressing dist/app")
            .expect_err("nothing to run");
        let text = format!("{err:#}");
        assert!(text.starts_with("ghost: compressing dist/app: "), "{text}");
        assert!(!text.contains("did not finish"), "{text}");
        assert!(!is_tool_timeout(&err), "{text}");
    }

    /// Every production body in a stage crate that runs a tool is bounded:
    /// through a [`ToolLimit`], through a `*_timeout` run helper, or it is
    /// listed in `UNBOUNDED` with the reason it needs no limit of its own.
    #[test]
    fn every_artifact_tool_spawn_runs_under_a_time_limit() {
        use crate::test_helpers::test_sources::{cached_regex, production_corpus};
        const UNBOUNDED: &[(&str, &str, usize, &str)] = &[
            (
                "cli/src/commands/publisher.rs",
                "run_publishers_in_crate_scopes",
                1,
                "runs the user's own publisher command, in release alone, held to its --timeout",
            ),
            (
                "core/src/docker_detect.rs",
                "buildx_available",
                1,
                "a probe that reports a version or a state and returns at once",
            ),
            (
                "core/src/determinism_runner.rs",
                "run_build_pipeline_subprocess",
                1,
                "the child `anodizer release` of the determinism harness ends itself at its own --timeout (3h by default) and bounds each tool it runs",
            ),
            (
                "core/src/partial.rs",
                "run_rustc_vv",
                1,
                "a probe that reports a version or a state and returns at once",
            ),
            (
                "core/src/harness_signing.rs",
                "gpg_on_path_is_msys",
                1,
                "a probe that reports a version or a state and returns at once",
            ),
            (
                "core/src/harness_signing.rs",
                "provision_cosign",
                2,
                "generates a throwaway signing key for the determinism harness",
            ),
            (
                "core/src/harness_signing.rs",
                "provision_apk",
                1,
                "generates a throwaway signing key for the determinism harness",
            ),
            (
                "core/src/harness_signing.rs",
                "provision_gpg",
                5,
                "generates a throwaway signing key for the determinism harness",
            ),
            (
                "core/src/tool_detect.rs",
                "recorded_output",
                2,
                "the ShellCommand primitives: a hook runs through run_limited under its own limit, and run_harvest and run_generate run only in release and build, held to their --timeout",
            ),
            (
                "core/src/tool_detect.rs",
                "recorded_status",
                2,
                "the ShellCommand primitives: a hook runs through run_limited under its own limit, and run_harvest and run_generate run only in release and build, held to their --timeout",
            ),
            (
                "core/src/tool_detect.rs",
                "run_checked",
                2,
                "the ShellCommand primitives: a hook runs through run_limited under its own limit, and run_harvest and run_generate run only in release and build, held to their --timeout",
            ),
            (
                "core/src/tool_detect.rs",
                "runs",
                1,
                "a probe that reports a version or a state and returns at once",
            ),
            (
                "core/src/tool_detect.rs",
                "tool_version",
                1,
                "a probe that reports a version or a state and returns at once",
            ),
            (
                "core/src/tool_detect.rs",
                "tool_runs_with_args",
                1,
                "a probe that reports a version or a state and returns at once",
            ),
            (
                "core/src/git/github_api/credential.rs",
                "gh_auth_token",
                1,
                "gh auth token makes no request; it reads the OS keyring, where gh waits at most 60 s a call and makes at most 2 calls",
            ),
            (
                "core/src/git/github_api.rs",
                "gh_is_available",
                1,
                "a probe that reports a version or a state and returns at once",
            ),
            (
                "core/src/git/remote.rs",
                "ssh_config_host",
                1,
                "ssh -G prints the config it resolves for a host and connects to nothing",
            ),
            (
                "core/src/git/mailmap.rs",
                "canonical_author_email_in",
                1,
                "a git command over the checkout, which takes seconds",
            ),
            (
                "core/src/git/tags/position.rs",
                "tag_position_in",
                1,
                "a git command over the checkout, which takes seconds",
            ),
            (
                "core/src/git/tags/position.rs",
                "rev_parse_verify_in",
                1,
                "a git command over the checkout, which takes seconds",
            ),
            (
                "core/src/git/tags/position.rs",
                "head_is_at_tag",
                1,
                "a git command over the checkout, which takes seconds",
            ),
            (
                "core/src/git/tags/position.rs",
                "get_tags_at_sha_in",
                1,
                "a git command over the checkout, which takes seconds",
            ),
            (
                "core/src/git/tags/mutate.rs",
                "delete_local_tag_in",
                1,
                "a git command over the checkout, which takes seconds",
            ),
            (
                "core/src/git/tags/discover.rs",
                "list_tags_with_prefix",
                1,
                "a git command over the checkout, which takes seconds",
            ),
            (
                "core/src/git/status.rs",
                "check_git_available",
                1,
                "a git command over the checkout, which takes seconds",
            ),
            (
                "core/src/git/worktree.rs",
                "add",
                1,
                "a git command over the checkout, which takes seconds",
            ),
            (
                "core/src/git/worktree.rs",
                "drop",
                1,
                "a git command over the checkout, which takes seconds",
            ),
            (
                "core/src/git/commits/rollback.rs",
                "read_git_identity",
                1,
                "a git command over the checkout, which takes seconds",
            ),
            (
                "core/src/git/commits/rollback.rs",
                "revert_commit_in",
                4,
                "a git command over the checkout, which takes seconds",
            ),
            (
                "core/src/git/commits/subjects.rs",
                "changelog_regenerated_recorded_in",
                1,
                "a git command over the checkout, which takes seconds",
            ),
            (
                "core/src/git/commits/repo_state.rs",
                "stage_and_commit_in",
                1,
                "a git command over the checkout, which takes seconds",
            ),
            (
                "core/src/git/commits/repo_state.rs",
                "paths_changed_since_tag_in",
                1,
                "a git command over the checkout, which takes seconds",
            ),
            (
                "core/src/git/remote.rs",
                "has_remote_in",
                1,
                "a git command over the checkout, which takes seconds",
            ),
            (
                "stage-dmg/src/lib.rs",
                "detach_stale_mount",
                1,
                "hdiutil detach of a mount a failed run left behind, which returns at once",
            ),
            (
                "stage-publish/src/util/commit.rs",
                "commit_and_push_with_opts",
                5,
                "git commands over a publisher's clone, which take seconds; its fetch and push run under GIT_REMOTE_READ_TIMEOUT and GIT_PUSH_TIMEOUT",
            ),
            (
                "stage-sign/src/lib.rs",
                "docker_sign_at_the_terminal",
                1,
                "a signer that may prompt on the terminal anodizer holds, where a timed child in a group of its own would be stopped reading it; the operator is there to end it",
            ),
            (
                "stage-appimage/src/lib.rs",
                "run_harvest",
                1,
                "runs a script the user wrote, in the archive and appimage stages that only release and build run, held to their --timeout",
            ),
            (
                "stage-archive/src/completions_gen.rs",
                "run_generate",
                1,
                "runs a script the user wrote, in the archive and appimage stages that only release and build run, held to their --timeout",
            ),
            (
                "stage-blob/src/kms.rs",
                "preflight_kms_cli_with_binary",
                1,
                "a probe that reports a version or a state and returns at once",
            ),
            (
                "stage-blob/src/kms.rs",
                "run_kms_cli_with_stdin",
                1,
                "a cloud KMS call over the network that encrypts a few bytes",
            ),
            (
                "stage-blob/src/kms.rs",
                "encrypt_with_kms",
                1,
                "a cloud KMS call over the network that encrypts a few bytes",
            ),
            (
                "stage-build/src/run_helpers.rs",
                "run_sequential",
                1,
                "compiles the project, which takes as long as the code needs; release and build, the only commands that run it, hold it to their --timeout",
            ),
            (
                "stage-build/src/run_helpers.rs",
                "run_parallel",
                1,
                "compiles the project, which takes as long as the code needs; release and build, the only commands that run it, hold it to their --timeout",
            ),
            (
                "stage-build/src/workspace.rs",
                "ensure_targets_installed",
                1,
                "rustup downloading a target's standard library, in release and build, held to their --timeout",
            ),
            (
                "stage-build/src/universal.rs",
                "build_universal_binary",
                1,
                "lipo joins two finished binaries, a copy that takes seconds",
            ),
            (
                "stage-build/src/command.rs",
                "zig_available",
                1,
                "a probe that reports a version or a state and returns at once",
            ),
            (
                "stage-changelog/src/github_native.rs",
                "generate_release_notes",
                1,
                "one GitHub API call through gh",
            ),
            (
                "stage-changelog/src/fetch/mod.rs",
                "run_git_log",
                1,
                "a git command over the checkout, which takes seconds",
            ),
            (
                "stage-docker/src/promote.rs",
                "promote_one",
                1,
                "a registry copy over the network, retried by the stage",
            ),
            (
                "stage-docker/src/run/manifest.rs",
                "process_docker_manifest",
                1,
                "a registry manifest push over the network, retried by the stage",
            ),
            (
                "stage-docker/src/detect.rs",
                "docker_supports_provenance",
                2,
                "a probe that reports a version or a state and returns at once",
            ),
            (
                "stage-docker/src/detect.rs",
                "is_docker_daemon_available",
                1,
                "a probe that reports a version or a state and returns at once",
            ),
            (
                "stage-docker/src/detect.rs",
                "probe_buildx_version",
                1,
                "a probe that reports a version or a state and returns at once",
            ),
            (
                "stage-docker/src/detect.rs",
                "check_buildx_driver",
                1,
                "a probe that reports a version or a state and returns at once",
            ),
            (
                "stage-notarize/src/retry.rs",
                "run_with_retry",
                1,
                "notarytool and rcodesign send the artifact to Apple's notary service over the network; the wait is held to notarize's own timeout, which the tool is handed",
            ),
            (
                "stage-publish/src/nix/publish/build.rs",
                "run_formatter",
                1,
                "formats one generated nix file",
            ),
            (
                "stage-publish/src/cargo/retry.rs",
                "run_cargo_publish_with_retry",
                1,
                "an upload to the crates.io registry, retried by the publisher",
            ),
            (
                "stage-publish/src/schema_validation/nfpm.rs",
                "check_deb_control",
                1,
                "reads the control fields of a finished package",
            ),
            (
                "stage-publish/src/schema_validation/nfpm.rs",
                "check_rpm_control",
                1,
                "reads the header of a finished package",
            ),
            (
                "stage-publish/src/schema_validation/mod.rs",
                "run_external_validator",
                1,
                "validates one generated manifest file",
            ),
            (
                "stage-publish/src/pypi/sdist.rs",
                "build_sdist",
                1,
                "maturin packs the source tree into a tarball, with no compile",
            ),
            (
                "stage-publish/src/npm/publish.rs",
                "run_npm_publish",
                1,
                "an upload to the npm registry",
            ),
            (
                "stage-publish/src/util/git_revert.rs",
                "git_succeeds",
                1,
                "a git command over the checkout, which takes seconds",
            ),
            (
                "stage-publish/src/util/git_revert.rs",
                "git_stdout",
                1,
                "a git command over the checkout, which takes seconds",
            ),
            (
                "stage-publish/src/util/git_revert.rs",
                "revert_commit_in",
                3,
                "a git command over the checkout, which takes seconds",
            ),
            (
                "stage-publish/src/util/cmd.rs",
                "run_git_in_envs",
                1,
                "a git command over the checkout, which takes seconds",
            ),
            (
                "stage-publish/src/util/cmd.rs",
                "run_git_in_redacted",
                1,
                "a git command over the checkout, which takes seconds",
            ),
            (
                "stage-sign/src/process/mod.rs",
                "run_at_the_terminal",
                1,
                "a signer that may prompt on the terminal anodizer holds, where a timed child in a group of its own would be stopped reading it; the operator is there to end it",
            ),
            (
                "stage-sign/src/helpers.rs",
                "default_sign_cmd",
                1,
                "a probe that reports a version or a state and returns at once",
            ),
            (
                "stage-source/src/archive.rs",
                "get_repo_root",
                1,
                "a git command over the checkout, which takes seconds",
            ),
            (
                "stage-verify-release/src/smoke.rs",
                "emulation_probe_failure",
                1,
                "a probe that reports a version or a state and returns at once",
            ),
            (
                "stage-verify-release/src/smoke.rs",
                "docker_available",
                1,
                "a probe that reports a version or a state and returns at once",
            ),
            (
                "stage-verify-release/src/smoke.rs",
                "probe_mount_strategy",
                1,
                "a probe that reports a version or a state and returns at once",
            ),
            (
                "stage-verify-release/src/smoke.rs",
                "run_smoke_bind",
                1,
                "runs the released binary's own smoke command in a container, after every artifact is built and published",
            ),
            (
                "stage-verify-release/src/smoke.rs",
                "run_smoke_copy",
                2,
                "runs the released binary's own smoke command in a container, after every artifact is built and published",
            ),
            (
                "stage-verify-release/src/smoke.rs",
                "run_smoke_copy_inner",
                2,
                "runs the released binary's own smoke command in a container, after every artifact is built and published",
            ),
            (
                "core/src/git/mod.rs",
                "git_capture_limited",
                1,
                "a git command over the checkout, which takes seconds; one that talks to a remote runs under GIT_PUSH_TIMEOUT or GIT_REMOTE_READ_TIMEOUT, except at a terminal anodizer holds, where ssh may ask for a passphrase",
            ),
            (
                "core/src/hooks.rs",
                "run_hook_at_the_terminal",
                1,
                "a hook that may prompt on the terminal anodizer holds, where a timed child in a group of its own would be stopped reading it; the operator is there to end it",
            ),
        ];
        let name = cached_regex(r"\bfn\s+(\w+)".to_string());
        // The CPU-bound tools over an artifact, each held to a ToolLimit.
        const LIMITED: &[(&str, &str, &str)] = &[
            (
                "stage-appimage/src/job.rs",
                "execute_appimage_job",
                "linuxdeploy",
            ),
            (
                "stage-dmg/src/lib.rs",
                "create_image",
                "hdiutil, mkisofs, genisoimage",
            ),
            (
                "stage-flatpak/src/helpers.rs",
                "run_flatpak_job",
                "flatpak-builder, flatpak build-bundle",
            ),
            (
                "stage-makeself/src/lib.rs",
                "execute_makeself_job",
                "makeself",
            ),
            (
                "stage-msi/src/build.rs",
                "execute_msi_build",
                "wix, candle, light",
            ),
            ("stage-nfpm/src/run/job.rs", "execute_nfpm_jobs", "nfpm"),
            (
                "stage-notarize/src/retry.rs",
                "run_status_with_retry",
                "rcodesign sign",
            ),
            (
                "stage-notarize/src/run.rs",
                "run_native_dmg",
                "codesign, xcrun stapler",
            ),
            (
                "stage-notarize/src/run.rs",
                "run_native_pkg",
                "productsign, xcrun stapler",
            ),
            ("stage-nsis/src/lib.rs", "run", "makensis"),
            (
                "stage-pkg/src/build.rs",
                "build_flat_pkg_linux",
                "mkbom, xar",
            ),
            ("stage-pkg/src/build.rs", "cpio_gzip_archive", "cpio"),
            ("stage-pkg/src/stage.rs", "run", "pkgbuild, productbuild"),
            (
                "stage-sbom/src/stage.rs",
                "run_sbom",
                "the sboms[].cmd cataloger",
            ),
            (
                "stage-sign/src/lib.rs",
                "run",
                "the docker_signs[].cmd signer",
            ),
            (
                "stage-sign/src/process/mod.rs",
                "execute_sign_job",
                "the signs[].cmd and binary_signs[].cmd signer",
            ),
            (
                "stage-snapcraft/src/build_stage.rs",
                "run_snap_jobs",
                "snapcraft",
            ),
            (
                "stage-source/src/archive.rs",
                "create_source_archive",
                "git archive",
            ),
            ("stage-srpm/src/lib.rs", "run", "rpmbuild"),
            ("stage-upx/src/lib.rs", "run", "upx"),
            ("core/src/hooks.rs", "run_hooks_inner", "the hook's shell"),
            (
                "core/src/docker_build.rs",
                "oci_build_fixture",
                "docker buildx build (determinism harness)",
            ),
            (
                "stage-publish/src/preflight/simulation.rs",
                "run_cargo_dry_run_with_binary",
                "cargo publish --dry-run (preflight)",
            ),
        ];
        let limit_run = cached_regex(
            r"\.(capture|capture_with_stdin|checked|checked_as_is|run_limited)\s*\(".to_string(),
        );
        let mut limited_hits = vec![0usize; LIMITED.len()];
        let mut offenders = Vec::new();
        let mut counted = vec![None::<usize>; UNBOUNDED.len()];
        let mut miscounted = Vec::new();
        for source in production_corpus() {
            let path = source.path.display().to_string().replace('\\', "/");
            if path.contains("/core/src/run/")
                || path.contains("/test_helpers/")
                || path.contains("/xtask/")
            {
                continue;
            }
            for body in &source.bodies {
                let code = crate::test_helpers::test_sources::without_comments(body);
                let function = name
                    .captures(body)
                    .map_or("?", |c| c.get(1).map_or("?", |m| m.as_str()));
                if let Some(at) = LIMITED
                    .iter()
                    .position(|(file, f, _)| path.ends_with(file) && *f == function)
                    && limit_run.is_match(&code)
                    && (code.contains("limit") || code.contains("ToolLimit"))
                {
                    limited_hits[at] += 1;
                }
                let spawns = unbounded_spawns(&code);
                if spawns == 0 {
                    continue;
                }
                match UNBOUNDED
                    .iter()
                    .position(|(file, f, _, _)| path.ends_with(file) && *f == function)
                {
                    Some(at) => {
                        *counted[at].get_or_insert(0) += spawns;
                    }
                    None => offenders.push(format!("{path}: fn {function} ({spawns} unbounded)")),
                }
            }
        }
        for ((file, function, expected, _), counted) in UNBOUNDED.iter().zip(&counted) {
            match counted {
                None => miscounted.push(format!(
                    "{file}: fn {function} spawns nothing unbounded; remove the entry"
                )),
                Some(n) if n != expected => miscounted.push(format!(
                    "{file}: fn {function} holds {n} unbounded spawns, the entry says {expected}; \
                     bound the new one with a ToolLimit or state it in the entry"
                )),
                Some(_) => {}
            }
        }
        assert!(
            offenders.is_empty() && miscounted.is_empty(),
            "run each tool under anodizer_core::run::ToolLimit, or list the body in UNBOUNDED \
             with its count and reason: {offenders:#?}\n{miscounted:#?}"
        );
        for ((file, function, tool), hits) in LIMITED.iter().zip(&limited_hits) {
            assert!(
                *hits > 0,
                "{file}: fn {function} no longer runs {tool} through its ToolLimit"
            );
        }
    }

    /// The spawns in `code` with no bound of their own: the run helpers
    /// without a timeout, the recorded spawns, and a `Command`'s own
    /// `.output()`, `.status()` and `.spawn()` in a body that builds a command
    /// or takes one as a parameter (`cmd: &mut Command`, `cmd: Command`). A
    /// response's `.status()` in a body with no command is no spawn.
    fn unbounded_spawns(code: &str) -> usize {
        use crate::test_helpers::test_sources::cached_regex;
        let unbounded_helper = cached_regex(
            r"\b(run_checked|run_checked_with_stdin|run_capture|recorded_output|recorded_status|recorded_spawn)\s*\(".to_string(),
        );
        let command_method = cached_regex(r"\.(output|status|spawn)\s*\(\s*\)".to_string());
        let builds_command = cached_regex(
            r"Command::new\s*\(|\b(command|command_for_env|command_in|git_command|git_command_in|shell_command)\s*\(".to_string(),
        );
        let command_parameter = cached_regex(
            r"\bfn\s+\w+\s*(<[^>]*>)?\s*\([^)]*:\s*&?\s*('\w+\s+)?(mut\s+)?(std::process::|tokio::process::|process::)?Command\b".to_string(),
        );
        let mut spawns = unbounded_helper.find_iter(code).count();
        if builds_command.is_match(code) || command_parameter.is_match(code) {
            spawns += command_method.find_iter(code).count();
        }
        spawns
    }

    #[test]
    fn a_spawn_on_a_command_parameter_is_counted_and_a_response_status_is_not() {
        for (code, expected) in [
            ("fn f(cmd: &mut Command) -> R { cmd.output() }", 1),
            (
                "fn f(cmd: &mut std::process::Command) { cmd.status(); cmd.spawn(); }",
                2,
            ),
            ("fn f(mut cmd: Command) { cmd.output() }", 1),
            (
                "fn f<'a>(log: &L, cmd: &'a mut Command) { cmd.status() }",
                1,
            ),
            (
                "fn f(cmd: &mut tokio::process::Command) { cmd.output() }",
                1,
            ),
            ("fn f() { let mut c = Command::new(\"x\"); c.output() }", 1),
            ("fn f() { run_checked(&mut c, log, \"x\") }", 1),
            ("fn f(resp: Response) { resp.status() }", 0),
            (
                "fn f(cmd: &mut Command) { run_checked_timeout(cmd, log, \"x\", t) }",
                0,
            ),
            ("fn f(cmd: &CommandLine) { x.status() }", 0),
        ] {
            assert_eq!(unbounded_spawns(code), expected, "{code}");
        }
    }

    /// The text between the parenthesis at `open` and the one that closes it,
    /// string literals read whole.
    fn call_args(code: &str, open: usize) -> &str {
        let bytes = code.as_bytes();
        let mut depth = 0usize;
        let mut i = open;
        while i < bytes.len() {
            match bytes[i] {
                b'"' => {
                    i += 1;
                    while i < bytes.len() && bytes[i] != b'"' {
                        if bytes[i] == b'\\' {
                            i += 1;
                        }
                        i += 1;
                    }
                }
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return &code[open + 1..i];
                    }
                }
                _ => {}
            }
            i += 1;
        }
        &code[open + 1..]
    }

    /// The top-level arguments of a call, split at its commas.
    fn split_args(args: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut depth = 0i32;
        let mut cur = String::new();
        let mut in_str = false;
        let mut escaped = false;
        for c in args.chars() {
            if in_str {
                cur.push(c);
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == '"' {
                    in_str = false;
                }
                continue;
            }
            match c {
                '"' => in_str = true,
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth -= 1,
                ',' if depth == 0 => {
                    out.push(cur.trim().to_string());
                    cur.clear();
                    continue;
                }
                _ => {}
            }
            cur.push(c);
        }
        if !cur.trim().is_empty() {
            out.push(cur.trim().to_string());
        }
        out
    }

    /// Every timeout key a `ToolLimit` names is the path an operator writes,
    /// with the entry's index in its brackets (`docker_signs[0].timeout`,
    /// never the entry's id), followed for a crate's own entry by the crate.
    #[test]
    fn every_timeout_key_names_its_entry_by_its_index() {
        use crate::test_helpers::test_sources::{cached_regex, production_corpus};
        // A key held in a variable, and where its text is written.
        const KEY_VARIABLES: &[(&str, &str, &str)] = &[
            (
                "stage-sign/src/process/sign_configs.rs",
                "timeout_key",
                r#""{sub_label}.timeout""#,
            ),
            (
                "stage-sign/src/process/authenticode.rs",
                "timeout_key",
                "timeout_key: &str,",
            ),
            (
                "core/src/hooks.rs",
                "timeout_key",
                "let timeout_key = key.timeout_key(",
            ),
            (
                "core/src/config/hook_keys.rs",
                "timeout_key",
                r#"format!("{}.timeout", self.entry(index))"#,
            ),
        ];
        // A key of a single block's own field, not an entry list's `timeout`.
        const BLOCK_KEYS: &[&str] = &[r#""preflight.cargo_dry_run_timeout""#];
        // One entry list per key, each the config path of a `timeout` field.
        const ROOTS: &[&str] = &[
            "appimages",
            "binary_signs",
            "dmgs",
            "docker_signs",
            "dockers_v2",
            "flatpaks",
            "makeselfs",
            "msis",
            "nfpms",
            "notarize.macos",
            "notarize.macos_native",
            "nsis",
            "pkgs",
            "sboms",
            "signs",
            "snapcrafts",
            "source",
            "srpms",
            "upx",
        ];
        let new_call = cached_regex(r"ToolLimit::new\s*\(".to_string());
        let key = cached_regex(
            r#"^(format!\()?"(?P<root>[a-z_0-9]+(\.[a-z_]+)?|\{\})(\[\{(?P<index>entry|index|idx|sign_idx|sign_index|params\.idx|\}|)\}?\])?(?P<field>(\.[a-z_]+)*)\.timeout( \(crate '\{[a-z_.]*\}'\))?""#
                .to_string(),
        );
        let mut roots = std::collections::BTreeSet::new();
        let mut offenders = Vec::new();
        let mut held = vec![false; KEY_VARIABLES.len()];
        let mut block_held = vec![false; BLOCK_KEYS.len()];
        for source in production_corpus() {
            let path = source.path.display().to_string().replace('\\', "/");
            let code = crate::test_helpers::test_sources::without_comments(&source.text);
            for (at, (file, _, written)) in KEY_VARIABLES.iter().enumerate() {
                if path.ends_with(file) && code.contains(written) {
                    held[at] = true;
                }
            }
            for call in new_call.find_iter(&code) {
                let args = split_args(call_args(&code, call.end() - 1));
                let Some(arg) = args.get(1) else {
                    offenders.push(format!("{path}: ToolLimit::new with no key"));
                    continue;
                };
                let arg = arg.trim_start_matches('&');
                if let Some(at) = BLOCK_KEYS.iter().position(|k| *k == arg.trim()) {
                    block_held[at] = true;
                    continue;
                }
                if let Some((_, name, _)) = KEY_VARIABLES.iter().find(|(file, name, _)| {
                    path.ends_with(file) && arg.trim_end_matches(".clone()") == *name
                }) {
                    let _ = name;
                    continue;
                }
                match key.captures(arg) {
                    Some(c) => {
                        let root = &c["root"];
                        if root != "{}" {
                            roots.insert(root.to_string());
                        }
                        if c.name("index").is_none() && !matches!(root, "source" | "srpms") {
                            offenders.push(format!("{path}: {arg} names no index"));
                        }
                        if root == "notarize.macos" || root == "notarize.macos_native" {
                            roots.insert(root.to_string());
                        }
                    }
                    None => offenders.push(format!("{path}: {arg}")),
                }
            }
        }
        // The two sign keys come from one variable whose root is chosen by
        // the slice: `signs` or `binary_signs`.
        roots.insert("signs".to_string());
        roots.insert("binary_signs".to_string());
        assert!(
            offenders.is_empty(),
            "spell each key as its config path, the entry's index in the brackets: {offenders:#?}"
        );
        for (key, held) in BLOCK_KEYS.iter().zip(&block_held) {
            assert!(held, "no ToolLimit names the block key {key}; remove it");
        }
        for ((file, name, written), held) in KEY_VARIABLES.iter().zip(&held) {
            assert!(held, "{file}: {name} is no longer written as {written}");
        }
        assert_eq!(
            roots.iter().map(String::as_str).collect::<Vec<_>>(),
            ROOTS,
            "the keys a ToolLimit names"
        );
    }

    /// A tool's work and key are printed in the timeout line as they are
    /// handed to the limit, so neither is built with `{:?}`, which prints
    /// `Some("…")` for a target and quotes a string.
    #[test]
    fn no_tool_limit_message_is_built_with_debug_formatting() {
        use crate::test_helpers::test_sources::{cached_regex, production_corpus};
        let call = cached_regex(
            r"(ToolLimit::new|\.capture|\.capture_with_stdin|\.checked)\s*\(|\b\w+\s*\("
                .to_string(),
        );
        let limit_word = cached_regex(r"\blimit\b|ToolLimit".to_string());
        let mut offenders = Vec::new();
        let mut read = 0usize;
        for source in production_corpus() {
            let path = source.path.display().to_string().replace('\\', "/");
            for body in &source.bodies {
                let code = crate::test_helpers::test_sources::without_comments(body);
                if !limit_word.is_match(&code) {
                    continue;
                }
                for m in call.find_iter(&code) {
                    let args = call_args(&code, m.end() - 1);
                    let named = m.as_str().starts_with("ToolLimit")
                        || m.as_str().starts_with(".capture")
                        || m.as_str().starts_with(".checked");
                    // A helper that forwards the message takes the limit as
                    // an argument of its own (`&limit`, `&job.limit`).
                    let forwards = split_args(args).iter().any(|a| {
                        let a = a.trim().trim_start_matches('&');
                        a == "limit" || a.ends_with(".limit") || a.ends_with("_limit")
                    });
                    if !named && !forwards {
                        continue;
                    }
                    read += 1;
                    if args.contains(":?}") || args.contains("Some(") {
                        offenders.push(format!(
                            "{path}: {}",
                            args.split_whitespace().collect::<Vec<_>>().join(" ")
                        ));
                    }
                }
            }
        }
        assert!(
            read > 40,
            "read {read} limit calls; the scan stopped seeing them"
        );
        offenders.sort();
        offenders.dedup();
        assert!(
            offenders.is_empty(),
            "print a target through anodizer_core::target::target_clause and every other \
             value with Display: {offenders:#?}"
        );
    }
}
