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

/// The limit one tool run is held to, and the names its timeout error prints.
#[derive(Debug, Clone)]
pub struct ToolLimit {
    tool: String,
    key: String,
    limit: Duration,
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
        }
    }

    /// Whether a tool that can prompt on the terminal (a signer asking for a
    /// passphrase) runs under the limit. It does not while anodizer holds the
    /// terminal foreground: a timed child runs in a process group of its own,
    /// and a terminal read from outside the foreground group stops it, so the
    /// prompt would hang until the kill. An unattended run (CI) has no
    /// terminal and is always bounded.
    pub fn bounds_a_terminal_prompt() -> bool {
        #[cfg(unix)]
        {
            !super::untimed::holds_terminal_foreground()
        }
        #[cfg(not(unix))]
        {
            true
        }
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
    /// dist/app`) in the timeout error and in the context of a spawn failure.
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
        format!(
            "{tool}: {what} did not finish within {limit} and was killed; raise {key} if it \
             needs longer (a step that holds the CPU until the job's time limit can get the \
             account's GitHub Actions disabled)",
            tool = self.tool,
            limit = HumanDuration(self.limit).as_humantime_string(),
            key = self.key,
        )
    }

    fn name_the_timeout(&self, run: Result<Output>, what: &str) -> Result<Output> {
        run.map_err(|e| {
            let timed_out = crate::retry::error_links(e.as_ref()).any(|link| {
                link.downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::TimedOut)
            });
            if timed_out {
                anyhow::anyhow!(self.timeout_message(what))
            } else {
                e.context(format!("{}: {what}", self.tool))
            }
        })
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
    }

    /// Every production body in a stage crate that runs a tool is bounded:
    /// through a [`ToolLimit`], through a `*_timeout` run helper, or it is
    /// listed in `UNBOUNDED` with the reason it needs no limit of its own.
    #[test]
    fn every_artifact_tool_spawn_runs_under_a_time_limit() {
        use crate::test_helpers::test_sources::{cached_regex, production_corpus};
        const UNBOUNDED: &[(&str, &str, &str)] = &[
            (
                "stage-appimage/src/lib.rs",
                "run_harvest",
                "runs a script the user wrote, held to the run's --timeout as every hook is",
            ),
            (
                "stage-archive/src/completions_gen.rs",
                "run_generate",
                "runs a script the user wrote, held to the run's --timeout as every hook is",
            ),
            (
                "stage-blob/src/kms.rs",
                "preflight_kms_cli_with_binary",
                "a probe that reports a version or a state and returns at once",
            ),
            (
                "stage-blob/src/kms.rs",
                "run_kms_cli_with_stdin",
                "a cloud KMS call over the network that encrypts a few bytes",
            ),
            (
                "stage-blob/src/kms.rs",
                "encrypt_with_kms",
                "a cloud KMS call over the network that encrypts a few bytes",
            ),
            (
                "stage-build/src/run_helpers.rs",
                "run_sequential",
                "compiles the project, which takes as long as the code needs; the run's --timeout holds it",
            ),
            (
                "stage-build/src/run_helpers.rs",
                "run_parallel",
                "compiles the project, which takes as long as the code needs; the run's --timeout holds it",
            ),
            (
                "stage-build/src/workspace.rs",
                "ensure_targets_installed",
                "rustup downloading a target's standard library",
            ),
            (
                "stage-build/src/universal.rs",
                "build_universal_binary",
                "lipo joins two finished binaries, a copy that takes seconds",
            ),
            (
                "stage-build/src/command.rs",
                "zig_available",
                "a probe that reports a version or a state and returns at once",
            ),
            (
                "stage-changelog/src/github_native.rs",
                "generate_release_notes",
                "one GitHub API call through gh",
            ),
            (
                "stage-changelog/src/fetch/mod.rs",
                "run_git_log",
                "a git command over the checkout, which takes seconds",
            ),
            (
                "stage-docker/src/promote.rs",
                "promote_one",
                "a registry copy over the network, retried by the stage",
            ),
            (
                "stage-docker/src/run/manifest.rs",
                "process_docker_manifest",
                "a registry manifest push over the network, retried by the stage",
            ),
            (
                "stage-docker/src/detect.rs",
                "docker_supports_provenance",
                "a probe that reports a version or a state and returns at once",
            ),
            (
                "stage-docker/src/detect.rs",
                "is_docker_daemon_available",
                "a probe that reports a version or a state and returns at once",
            ),
            (
                "stage-docker/src/detect.rs",
                "probe_buildx_version",
                "a probe that reports a version or a state and returns at once",
            ),
            (
                "stage-docker/src/detect.rs",
                "check_buildx_driver",
                "a probe that reports a version or a state and returns at once",
            ),
            (
                "stage-notarize/src/retry.rs",
                "run_with_retry",
                "Apple's notary service over the network; the wait is held to notarize's own timeout",
            ),
            (
                "stage-notarize/src/retry.rs",
                "run_status_with_retry",
                "Apple's notary service over the network; the wait is held to notarize's own timeout",
            ),
            (
                "stage-notarize/src/run.rs",
                "run_native_dmg",
                "codesign and notarytool on a finished bundle; the notary wait is held to notarize's own timeout",
            ),
            (
                "stage-notarize/src/run.rs",
                "run_native_pkg",
                "productsign and notarytool on a finished package; the notary wait is held to notarize's own timeout",
            ),
            (
                "stage-publish/src/nix/publish/build.rs",
                "run_formatter",
                "formats one generated nix file",
            ),
            (
                "stage-publish/src/cargo/retry.rs",
                "run_cargo_publish_with_retry",
                "an upload to the crates.io registry, retried by the publisher",
            ),
            (
                "stage-publish/src/cargo/publisher.rs",
                "rollback",
                "a cargo yank, one registry call",
            ),
            (
                "stage-publish/src/schema_validation/nfpm.rs",
                "check_deb_control",
                "reads the control fields of a finished package",
            ),
            (
                "stage-publish/src/schema_validation/nfpm.rs",
                "check_rpm_control",
                "reads the header of a finished package",
            ),
            (
                "stage-publish/src/schema_validation/mod.rs",
                "run_external_validator",
                "validates one generated manifest file",
            ),
            (
                "stage-publish/src/pypi/sdist.rs",
                "build_sdist",
                "maturin packs the source tree into a tarball, with no compile",
            ),
            (
                "stage-publish/src/npm/promote.rs",
                "dist_tag_add",
                "one npm registry call",
            ),
            (
                "stage-publish/src/npm/promote.rs",
                "capture",
                "one npm registry call",
            ),
            (
                "stage-publish/src/npm/publish.rs",
                "run_npm_publish",
                "an upload to the npm registry",
            ),
            (
                "stage-publish/src/npm/auth.rs",
                "version_already_published",
                "one npm registry call",
            ),
            (
                "stage-publish/src/npm/unpublish.rs",
                "run_npm_unpublish",
                "one npm registry call",
            ),
            (
                "stage-publish/src/npm/unpublish.rs",
                "confirm_absent",
                "one npm registry call",
            ),
            (
                "stage-publish/src/npm/unpublish.rs",
                "package_visible_to_token",
                "one npm registry call",
            ),
            (
                "stage-publish/src/util/git_revert.rs",
                "git_succeeds",
                "a git command over the checkout, which takes seconds",
            ),
            (
                "stage-publish/src/util/git_revert.rs",
                "git_stdout",
                "a git command over the checkout, which takes seconds",
            ),
            (
                "stage-publish/src/util/git_revert.rs",
                "revert_commit_in",
                "a git command over the checkout, which takes seconds",
            ),
            (
                "stage-publish/src/util/cmd.rs",
                "run_git_in_envs",
                "a git command over the checkout, which takes seconds",
            ),
            (
                "stage-publish/src/util/cmd.rs",
                "run_git_in_redacted",
                "a git command over the checkout, which takes seconds",
            ),
            (
                "stage-publish/src/preflight/simulation.rs",
                "run_cargo_dry_run_with_binary",
                "compiles the project, which takes as long as the code needs; the run's --timeout holds it",
            ),
            (
                "stage-sbom/src/builtin.rs",
                "get_repo_root",
                "a git command over the checkout, which takes seconds",
            ),
            (
                "stage-sign/src/process/mod.rs",
                "run_at_the_terminal",
                "a signer that may prompt on the terminal anodizer holds, where a timed child in a group of its own would be stopped reading it; the operator is there to end it",
            ),
            (
                "stage-sign/src/helpers.rs",
                "default_sign_cmd",
                "a probe that reports a version or a state and returns at once",
            ),
            (
                "stage-sign/src/verify.rs",
                "derive_cosign_public_key",
                "cosign prints the public half of a key file",
            ),
            (
                "stage-sign/src/keyload.rs",
                "verify_cosign_key_loads_with_env",
                "cosign prints the public half of a key file",
            ),
            (
                "stage-source/src/archive.rs",
                "get_repo_root",
                "a git command over the checkout, which takes seconds",
            ),
            (
                "stage-verify-release/src/smoke.rs",
                "emulation_probe_failure",
                "a probe that reports a version or a state and returns at once",
            ),
            (
                "stage-verify-release/src/smoke.rs",
                "docker_available",
                "a probe that reports a version or a state and returns at once",
            ),
            (
                "stage-verify-release/src/smoke.rs",
                "probe_mount_strategy",
                "a probe that reports a version or a state and returns at once",
            ),
            (
                "stage-verify-release/src/smoke.rs",
                "run_smoke_bind",
                "runs the released binary's own smoke command in a container, after every artifact is built and published",
            ),
            (
                "stage-verify-release/src/smoke.rs",
                "run_smoke_copy",
                "runs the released binary's own smoke command in a container, after every artifact is built and published",
            ),
            (
                "stage-verify-release/src/smoke.rs",
                "run_smoke_copy_inner",
                "runs the released binary's own smoke command in a container, after every artifact is built and published",
            ),
        ];
        let spawn = cached_regex(
            r"\b(run_checked|run_checked_with_stdin|run_capture|recorded_output|recorded_status|recorded_spawn|run_checked_timeout|run_capture_timeout|run_checked_with_stdin_timeout)\s*\(".to_string(),
        );
        let bounded = cached_regex(
            r"ToolLimit|\b(run_checked_timeout|run_capture_timeout|run_checked_with_stdin_timeout|run_git_in_timeout)\s*\(|\.(capture|capture_with_stdin|checked)\s*\(".to_string(),
        );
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
        ];
        let limit_run = cached_regex(r"\.(capture|capture_with_stdin|checked)\s*\(".to_string());
        let mut limited_hits = vec![0usize; LIMITED.len()];
        let mut offenders = Vec::new();
        let mut hits = vec![0usize; UNBOUNDED.len()];
        for source in production_corpus() {
            let path = source.path.display().to_string().replace('\\', "/");
            if !path.contains("/stage-") {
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
                if !spawn.is_match(&code) {
                    continue;
                }
                if bounded.is_match(&code) {
                    continue;
                }
                match UNBOUNDED
                    .iter()
                    .position(|(file, f, _)| path.ends_with(file) && *f == function)
                {
                    Some(at) => hits[at] += 1,
                    None => offenders.push(format!("{path}: fn {function}")),
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "run each tool under anodizer_core::run::ToolLimit, or list the body in UNBOUNDED \
             with its reason: {offenders:#?}"
        );
        for ((file, function, _), hits) in UNBOUNDED.iter().zip(&hits) {
            assert!(
                *hits > 0,
                "{file}: fn {function} spawns nothing unbounded; remove the entry"
            );
        }
        for ((file, function, tool), hits) in LIMITED.iter().zip(&limited_hits) {
            assert!(
                *hits > 0,
                "{file}: fn {function} no longer runs {tool} through its ToolLimit"
            );
        }
    }
}
