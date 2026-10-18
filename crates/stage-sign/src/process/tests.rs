use super::*;

#[cfg(test)]
mod faked_time_tests {
    use super::inject_gpg_faked_system_time;
    use anodizer_core::MapEnvSource;

    fn env_with_sde(value: &str) -> MapEnvSource {
        MapEnvSource::new().with("SOURCE_DATE_EPOCH", value)
    }

    fn env_without_sde() -> MapEnvSource {
        MapEnvSource::new()
    }

    #[test]
    fn injects_after_first_arg_for_gpg_with_sde() {
        let env = env_with_sde("1715000000");
        let mut args = vec![
            "--batch".into(),
            "--local-user".into(),
            "ABCD".into(),
            "--detach-sig".into(),
            "file".into(),
        ];
        inject_gpg_faked_system_time("gpg", &mut args, &env);
        assert_eq!(args[0], "--batch");
        assert_eq!(args[1], "--faked-system-time=1715000000!");
        assert_eq!(args[2], "--local-user");
    }

    #[test]
    fn no_inject_when_sde_unset() {
        let env = env_without_sde();
        let mut args = vec!["--batch".into(), "--detach-sig".into()];
        inject_gpg_faked_system_time("gpg", &mut args, &env);
        assert_eq!(args, vec!["--batch".to_string(), "--detach-sig".into()]);
    }

    /// An empty source date is unset, so no `--faked-system-time=!` reaches
    /// gpg; the older spelling is read when it is the only one set.
    #[test]
    fn an_empty_source_date_adds_no_faked_time_and_the_older_spelling_is_read_trimmed() {
        let mut args = vec!["--batch".into()];
        inject_gpg_faked_system_time("gpg", &mut args, &env_with_sde(""));
        assert_eq!(args, vec!["--batch".to_string()]);

        let env = MapEnvSource::new().with("ANODIZE_SOURCE_DATE_EPOCH", " 1715000000 ");
        inject_gpg_faked_system_time("gpg", &mut args, &env);
        assert_eq!(args[1], "--faked-system-time=1715000000!");
    }

    #[test]
    fn no_inject_when_cmd_is_not_gpg() {
        let env = env_with_sde("1715000000");
        let mut args = vec!["sign-blob".into(), "--key=env://KEY".into()];
        inject_gpg_faked_system_time("cosign", &mut args, &env);
        assert_eq!(
            args,
            vec!["sign-blob".to_string(), "--key=env://KEY".into()]
        );
    }

    #[test]
    fn no_inject_when_user_already_passed_faked_system_time() {
        let env = env_with_sde("1715000000");
        let mut args = vec![
            "--batch".into(),
            "--faked-system-time=999!".into(),
            "--detach-sig".into(),
        ];
        inject_gpg_faked_system_time("gpg", &mut args, &env);
        let count = args
            .iter()
            .filter(|a| a.starts_with("--faked-system-time"))
            .count();
        assert_eq!(count, 1);
        assert_eq!(args[1], "--faked-system-time=999!");
    }

    #[test]
    fn injects_for_gpg2_and_absolute_gpg_path() {
        // Regression: the injection once required cmd == "gpg" EXACT, so
        // gpg2/absolute-path configs silently produced timestamp-drifting
        // signatures under SOURCE_DATE_EPOCH.
        for cmd in ["gpg2", "/usr/bin/gpg"] {
            let env = env_with_sde("1715000000");
            let mut args = vec!["--batch".into(), "--detach-sig".into()];
            inject_gpg_faked_system_time(cmd, &mut args, &env);
            assert_eq!(
                args[1], "--faked-system-time=1715000000!",
                "injection must fire for cmd '{cmd}'"
            );
        }
    }

    #[test]
    fn injects_at_position_zero_when_args_empty() {
        let env = env_with_sde("42");
        let mut args: Vec<String> = vec![];
        inject_gpg_faked_system_time("gpg", &mut args, &env);
        assert_eq!(args, vec!["--faked-system-time=42!".to_string()]);
    }
}

#[cfg(test)]
mod harden_cosign_tests {
    use super::{harden_cosign_args_for_harness, is_keyless_cosign};
    use anodizer_core::MapEnvSource;
    use anodizer_core::config::Config;
    use anodizer_core::context::{Context, ContextOptions};

    /// Build a Context whose injected env carries (or omits) the harness marker.
    fn ctx_with_harness(harness: bool) -> Context {
        let mut ctx = Context::new(Config::default(), ContextOptions::default());
        let env = if harness {
            MapEnvSource::new().with("ANODIZER_IN_DETERMINISM_HARNESS", "1")
        } else {
            MapEnvSource::new()
        };
        ctx.set_env_source(env);
        ctx
    }

    fn args(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn appends_tlog_false_for_keyed_cosign_under_harness() {
        let ctx = ctx_with_harness(true);
        let out = harden_cosign_args_for_harness(
            "cosign",
            args(&[
                "sign-blob",
                "--key=env://COSIGN_KEY",
                "--bundle=cosign.bundle",
                "--yes",
                "artifact",
            ]),
            &ctx,
        );
        assert_eq!(out.last().map(String::as_str), Some("--tlog-upload=false"));
        assert_eq!(
            out.iter()
                .filter(|a| a.starts_with("--tlog-upload"))
                .count(),
            1,
            "appended exactly once: {out:?}"
        );
    }

    #[test]
    fn unchanged_when_not_under_harness() {
        let ctx = ctx_with_harness(false);
        let input = args(&["sign-blob", "--key=env://COSIGN_KEY", "artifact"]);
        let out = harden_cosign_args_for_harness("cosign", input.clone(), &ctx);
        assert_eq!(out, input);
    }

    #[test]
    fn unchanged_for_non_cosign_cmd() {
        let ctx = ctx_with_harness(true);
        let input = args(&["--detach-sig", "--key=secret", "artifact"]);
        let out = harden_cosign_args_for_harness("gpg", input.clone(), &ctx);
        assert_eq!(out, input);
    }

    #[test]
    fn unchanged_for_keyless_cosign() {
        let ctx = ctx_with_harness(true);
        let input = args(&["sign-blob", "--bundle=cosign.bundle", "--yes", "artifact"]);
        let out = harden_cosign_args_for_harness("cosign", input.clone(), &ctx);
        assert_eq!(out, input);
    }

    #[test]
    fn unchanged_when_tlog_already_pinned() {
        let ctx = ctx_with_harness(true);

        let eq_true = args(&["sign-blob", "--key=k", "--tlog-upload=true", "a"]);
        assert_eq!(
            harden_cosign_args_for_harness("cosign", eq_true.clone(), &ctx),
            eq_true
        );

        // cosign reads `--tlog-upload false` as the bare flag (upload on) and
        // a positional `false`, so the operator's explicit choice here is on.
        let two_token = args(&["sign-blob", "--key=k", "--tlog-upload", "false", "a"]);
        assert_eq!(
            harden_cosign_args_for_harness("cosign", two_token.clone(), &ctx),
            two_token
        );
        assert_eq!(
            crate::verify::tlog_upload_setting(&two_token),
            Some(true),
            "the hardener and the verify leg read the same value"
        );

        let eq_false = args(&["sign-blob", "--key=k", "--tlog-upload=false", "a"]);
        let out = harden_cosign_args_for_harness("cosign", eq_false, &ctx);
        assert_eq!(
            out.iter()
                .filter(|a| a.starts_with("--tlog-upload"))
                .count(),
            1,
            "no duplicate when already set to false: {out:?}"
        );
    }

    #[test]
    fn a_flag_after_the_terminator_is_not_an_operator_choice() {
        let ctx = ctx_with_harness(true);
        let out = harden_cosign_args_for_harness(
            "cosign",
            args(&["sign-blob", "--key=k", "--", "--tlog-upload=true"]),
            &ctx,
        );
        assert_eq!(
            out,
            args(&[
                "sign-blob",
                "--key=k",
                "--tlog-upload=false",
                "--",
                "--tlog-upload=true"
            ]),
            "the flag goes before the terminator so cosign reads it"
        );
        assert!(crate::verify::tlog_upload_disabled(&out));
    }

    #[test]
    fn a_key_after_the_terminator_leaves_the_invocation_keyless() {
        let ctx = ctx_with_harness(true);
        let input = args(&["sign-blob", "--yes", "--", "--key=k"]);
        assert!(is_keyless_cosign("cosign", &input));
        assert_eq!(
            harden_cosign_args_for_harness("cosign", input.clone(), &ctx),
            input
        );
    }

    #[test]
    fn matches_cosign_basename_through_path() {
        let ctx = ctx_with_harness(true);
        let out = harden_cosign_args_for_harness(
            "/usr/local/bin/cosign",
            args(&["sign-blob", "--key=env://COSIGN_KEY", "artifact"]),
            &ctx,
        );
        assert_eq!(out.last().map(String::as_str), Some("--tlog-upload=false"));
    }

    #[test]
    fn appends_tlog_false_for_two_token_key_form() {
        let ctx = ctx_with_harness(true);
        let out = harden_cosign_args_for_harness(
            "cosign",
            args(&[
                "sign-blob",
                "--key",
                "env://COSIGN_KEY",
                "--yes",
                "artifact",
            ]),
            &ctx,
        );
        assert_eq!(out.last().map(String::as_str), Some("--tlog-upload=false"));
    }
}

/// The `signature`/`certificate` outputs a sign job registers, and whether the
/// signer that is about to "run" actually writes them.
mod missing_output_warning {
    use super::*;
    use anodizer_core::artifact::{Artifact, ArtifactKind};
    use anodizer_core::log::{StageLogger, Verbosity};
    use anodizer_core::test_helpers::fake_tool::FakeToolDir;

    /// A signer that exits 0 and writes nothing, on whichever platform the
    /// suite is running: the code under test asks `std::fs::exists`, which has
    /// no platform behaviour to gate on.
    fn noop_signer() -> FakeToolDir {
        let dir = FakeToolDir::new();
        dir.tool("noop-signer").install();
        dir
    }

    /// A sign job whose command exits 0 without writing anything, registering
    /// one artifact per path in `outputs`.
    fn job_registering(signer: &FakeToolDir, outputs: &[std::path::PathBuf]) -> SignJob {
        SignJob {
            cmd: signer
                .tool_path("noop-signer")
                .to_string_lossy()
                .into_owned(),
            args: Vec::new(),
            stdin_data: None,
            env: None,
            redact_extra: Vec::new(),
            env_remove: Vec::new(),
            label: "sign".to_string(),
            id_label: "default".to_string(),
            artifact_display: "app.tar.gz".to_string(),
            signature_display: "app.tar.gz.sig".to_string(),
            certificate_display: None,
            output_flag: false,
            new_artifacts: outputs
                .iter()
                .map(|p| Artifact {
                    kind: ArtifactKind::Signature,
                    path: p.clone(),
                    name: p
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    target: None,
                    crate_name: "app".to_string(),
                    metadata: Default::default(),
                    size: None,
                })
                .collect(),
            rename_after: None,
            authenticode_result: None,
            verify: None,
            limit: Some(anodizer_core::run::ToolLimit::new(
                "noop-signer",
                "signs[0].timeout",
                None,
                anodizer_core::config::SignConfig::DEFAULT_TIMEOUT,
            )),
        }
    }

    #[test]
    fn sign_job_warns_when_the_signer_writes_no_signature() {
        let signer = noop_signer();
        let dir = tempfile::tempdir().expect("tempdir");
        let sig = dir.path().join("app.tar.gz.sig");
        let (log, cap) = StageLogger::with_capture("sign", Verbosity::Normal);
        execute_sign_job(&job_registering(&signer, std::slice::from_ref(&sig)), &log)
            .expect("a signer exiting 0 must not fail the job");
        let warnings: Vec<String> = cap
            .all_messages()
            .into_iter()
            .filter(|(lvl, _)| *lvl == anodizer_core::log::LogLevel::Warn)
            .map(|(_, m)| m)
            .collect();
        assert_eq!(warnings.len(), 1, "exactly one warning; got {warnings:?}");
        assert!(
            warnings[0].contains("did not write") && warnings[0].contains("app.tar.gz.sig"),
            "the warning must name the file the signer skipped; got {warnings:?}"
        );
    }

    #[test]
    fn sign_job_is_silent_when_the_signature_exists() {
        let signer = noop_signer();
        let dir = tempfile::tempdir().expect("tempdir");
        let sig = dir.path().join("app.tar.gz.sig");
        std::fs::write(&sig, b"signature").expect("write signature");
        let (log, cap) = StageLogger::with_capture("sign", Verbosity::Normal);
        execute_sign_job(&job_registering(&signer, &[sig]), &log).expect("sign job must succeed");
        assert_eq!(
            cap.warn_count(),
            0,
            "a written signature warns about nothing"
        );
    }

    #[test]
    fn sign_job_warns_exactly_once_per_missing_artifact() {
        let signer = noop_signer();
        let dir = tempfile::tempdir().expect("tempdir");
        let sig = dir.path().join("app.tar.gz.sig");
        let cert = dir.path().join("app.tar.gz.pem");
        let bundle = dir.path().join("app.tar.gz.bundle");
        std::fs::write(&sig, b"signature").expect("write signature");
        let (log, cap) = StageLogger::with_capture("sign", Verbosity::Normal);
        execute_sign_job(
            &job_registering(&signer, &[sig, cert.clone(), bundle.clone()]),
            &log,
        )
        .expect("sign job must succeed");
        let warnings: Vec<String> = cap
            .all_messages()
            .into_iter()
            .filter(|(lvl, _)| *lvl == anodizer_core::log::LogLevel::Warn)
            .map(|(_, m)| m)
            .collect();
        assert_eq!(
            warnings.len(),
            2,
            "one warning per missing output and none for the written one; got {warnings:?}"
        );
        for missing in [&cert, &bundle] {
            let name = missing.file_name().unwrap().to_string_lossy().into_owned();
            assert_eq!(
                warnings.iter().filter(|w| w.contains(&name)).count(),
                1,
                "{name} must be warned about exactly once; got {warnings:?}"
            );
        }
        assert!(
            !warnings.iter().any(|w| w.contains("app.tar.gz.sig")),
            "the written signature warns about nothing; got {warnings:?}"
        );
    }

    /// A signer that closes its stdin and keeps running fails the stdin
    /// write; the job ends the signer before it returns the error, so no
    /// signer outlives a failed job.
    #[test]
    #[cfg(unix)]
    fn a_failed_stdin_write_ends_the_signer_before_the_job_returns() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("signer.pid");
        let job = SignJob {
            cmd: "sh".to_string(),
            args: vec![
                "-c".to_string(),
                format!(
                    "echo $$ > '{}'; exec 0<&-; exec sleep 30",
                    pid_file.display()
                ),
            ],
            stdin_data: Some(vec![b'x'; 16 << 20]),
            // The terminal path: a bounded run ignores a closed stdin and
            // ends the signer at its limit instead.
            limit: None,
            ..job_registering(&noop_signer(), &[])
        };
        let (log, _cap) = StageLogger::with_capture("sign", Verbosity::Normal);
        let err = execute_sign_job(&job, &log).expect_err("the stdin write fails");
        assert!(
            format!("{err:#}").contains("failed to write stdin for app.tar.gz"),
            "{err:#}"
        );
        let pid = std::fs::read_to_string(&pid_file).expect("the signer wrote its pid");
        let alive = std::process::Command::new("kill")
            .args(["-0", pid.trim()])
            .stderr(std::process::Stdio::null())
            .status()
            .expect("kill runs")
            .success();
        if alive {
            let _ = std::process::Command::new("kill").arg(pid.trim()).status();
        }
        assert!(!alive, "the signer {} outlived the failed job", pid.trim());
    }

    /// A signer that outlives its `timeout:` is ended with its process tree,
    /// and the job fails with the one-line message naming the signer, the
    /// artifact, the limit and the key that raises it.
    #[test]
    fn a_signer_past_its_timeout_is_ended_and_named() {
        let dir = FakeToolDir::new();
        dir.tool("slow-signer").sleeps(30).install();
        let job = SignJob {
            cmd: dir.tool_path("slow-signer").to_string_lossy().into_owned(),
            limit: Some(anodizer_core::run::ToolLimit::new(
                "slow-signer",
                "signs[0].timeout",
                Some(&anodizer_core::config::HumanDuration(
                    std::time::Duration::from_millis(300),
                )),
                anodizer_core::config::SignConfig::DEFAULT_TIMEOUT,
            )),
            ..job_registering(&noop_signer(), &[])
        };
        let (log, _cap) = StageLogger::with_capture("sign", Verbosity::Normal);
        let started = std::time::Instant::now();
        let err = execute_sign_job(&job, &log).expect_err("the signer times out");
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
        assert_eq!(
            format!("{err:#}"),
            "slow-signer: signing app.tar.gz did not finish within 300ms and was killed; \
             raise signs[0].timeout if it needs longer (a step that holds the CPU until the \
             job's time limit can get the account's GitHub Actions disabled)"
        );
    }

    #[test]
    fn a_signer_past_its_timeout_is_not_retried() {
        let dir = FakeToolDir::new();
        dir.tool("slow-signer").sleeps(30).install();
        let job = SignJob {
            cmd: dir.tool_path("slow-signer").to_string_lossy().into_owned(),
            limit: Some(anodizer_core::run::ToolLimit::new(
                "slow-signer",
                "signs[0].timeout",
                Some(&anodizer_core::config::HumanDuration(
                    std::time::Duration::from_millis(300),
                )),
                anodizer_core::config::SignConfig::DEFAULT_TIMEOUT,
            )),
            ..job_registering(&noop_signer(), &[])
        };
        let (log, cap) = StageLogger::with_capture("sign", Verbosity::Normal);
        let mut attempts = 0;
        let started = std::time::Instant::now();
        let err = crate::process::retry_transient(
            &crate::process::COSIGN_TRANSIENT_RETRY,
            &log,
            "app.tar.gz",
            &mut || {
                attempts += 1;
                execute_sign_job(&job, &log)
            },
        )
        .expect_err("the signer times out");
        assert_eq!(attempts, 1, "a timeout is final: {err:#}");
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
        assert!(anodizer_core::run::is_tool_timeout(&err), "{err:#}");
        assert_eq!(cap.warn_count(), 0, "no retry warning for a timeout");
        assert!(
            format!("{err:#}").contains("raise signs[0].timeout if it needs longer"),
            "{err:#}"
        );
    }

    #[test]
    fn sign_job_with_no_new_artifacts_never_warns() {
        // The in-place Authenticode shape registers nothing, so there is no
        // output path to miss.
        let signer = noop_signer();
        let (log, cap) = StageLogger::with_capture("sign", Verbosity::Normal);
        execute_sign_job(&job_registering(&signer, &[]), &log).expect("sign job must succeed");
        assert_eq!(
            cap.warn_count(),
            0,
            "a job registering nothing warns about nothing"
        );
    }
}
