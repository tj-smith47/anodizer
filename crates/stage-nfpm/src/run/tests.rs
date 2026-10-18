use super::*;

/// Build a job whose "nfpm" is a stub script printing `msg` to stdout
/// (where nfpm reports its errors) and exiting 1.
#[cfg(unix)]
fn failing_job(dir: &tempfile::TempDir, msg: &str) -> NfpmJob {
    let stub = dir.path().join("nfpm-stub.sh");
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &stub,
        &format!("#!/bin/sh\necho '{msg}'\nexit 1\n"),
    );
    NfpmJob {
        _tmp_dir: tempfile::TempDir::new().unwrap(),
        pkg_path: dir.path().join("out.msix"),
        format: "msix".to_string(),
        cmd_args: vec![stub.to_string_lossy().into_owned()],
        mtime: None,
        mtime_repr: None,
        extra_env: Vec::new(),
        target: None,
        crate_name: "demo".to_string(),
        pkg_metadata: Default::default(),
        limit: anodizer_core::run::ToolLimit::new(
            "nfpm",
            "nfpms[0].timeout (crate 'demo')",
            None,
            anodizer_core::config::NfpmConfig::DEFAULT_TIMEOUT,
        ),
    }
}

#[cfg(unix)]
fn quiet_log() -> anodizer_core::log::StageLogger {
    anodizer_core::log::StageLogger::new("nfpm", anodizer_core::log::Verbosity::Quiet)
}

/// An nfpm argument can repeat a value the job's own env carries, and the
/// verbose `running …` echo prints the whole argv: the echo is masked against
/// that env and the failure never carries the value.
#[test]
#[cfg(unix)]
fn the_nfpm_echo_masks_a_job_env_value_repeated_in_the_argv() {
    let secret = "hunter2-nfpm-argv-secret";
    let dir = tempfile::TempDir::new().unwrap();
    let mut job = failing_job(&dir, "packaging failed");
    job.cmd_args.push(format!("--passphrase={secret}"));
    job.extra_env
        .push(("NFPM_MSIX_PASSPHRASE".to_string(), secret.to_string()));

    let (log, capture) = anodizer_core::log::StageLogger::with_capture(
        "nfpm",
        anodizer_core::log::Verbosity::Verbose,
    );
    let err = execute_nfpm_jobs(&[job], 1, &log).expect_err("stub exits 1");
    let text = format!("{err:#}");
    assert!(
        !text.contains(secret),
        "the value leaked into the error: {text}"
    );
    let logged: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
    assert!(
        logged
            .iter()
            .any(|m| m.starts_with("running ") && m.contains("--passphrase=$NFPM_MSIX_PASSPHRASE")),
        "the argv echo must be captured with the value masked: {logged:?}"
    );
    assert!(
        !logged.iter().any(|m| m.contains(secret)),
        "the job env value leaked into the log: {logged:?}"
    );
}

/// The minimum-version hint fires only on the unregistered-packager
/// signature an old nfpm emits. Other msix failures get no hint.
#[test]
#[cfg(unix)]
fn msix_version_minimum_hint_scoped_to_unregistered_packager() {
    let dir = tempfile::TempDir::new().unwrap();
    let job = failing_job(&dir, "no packager registered for the format msix");
    let err = execute_nfpm_jobs(&[job], 1, &quiet_log()).expect_err("stub exits 1");
    assert!(
        format!("{err:#}").contains("requires nfpm >= 2.46.0"),
        "hint must fire on the unregistered-packager signature: {err:#}"
    );

    let job = failing_job(&dir, "package msix.applications must be provided");
    let err = execute_nfpm_jobs(&[job], 1, &quiet_log()).expect_err("stub exits 1");
    assert!(
        !format!("{err:#}").contains("requires nfpm >= 2.46.0"),
        "hint must NOT fire on a config-validation failure: {err:#}"
    );
}

/// `v1` is the baseline x86-64 level, so it names no Debian architecture
/// variant; only the optimized levels do, and only on amd64.
#[test]
fn deb_arch_variant_drops_v1() {
    let table = [
        ("amd64", Some("v1"), None),
        ("amd64", Some(""), None),
        ("amd64", None, None),
        ("amd64", Some("v3"), Some("v3")),
        ("arm64", Some("v1"), None),
        ("arm64", Some("v3"), None),
    ];
    for (arch, variant, want) in table {
        assert_eq!(
            deb_arch_variant(arch, variant).as_deref(),
            want,
            "deb_arch_variant({arch}, {variant:?})"
        );
    }
}

/// Two amd64 builds of one crate on one target triple, differing only in
/// their micro-arch level: the baseline package stamps no variant and the
/// optimized one stamps its own level, whether or not the
/// config declares a `deb:` block.
#[test]
fn deb_package_has_no_amd64v1_architecture() {
    use anodizer_core::config::{Config, CrateConfig, NfpmConfig, NfpmDebConfig};

    for declares_deb_block in [false, true] {
        let tmp = tempfile::TempDir::new().unwrap();
        let nfpm_cfg = NfpmConfig {
            package_name: Some("myapp".to_string()),
            formats: vec!["deb".to_string()],
            maintainer: Some("Jane Doe <jane@example.com>".to_string()),
            file_name_template: Some("myapp_{{ .Version }}{{ .Amd64 }}".to_string()),
            deb: declares_deb_block.then(|| NfpmDebConfig {
                compression: Some("gzip".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let config = Config {
            project_name: "myapp".to_string(),
            dist: tmp.path().join("dist"),
            crates: vec![CrateConfig {
                name: "myapp".to_string(),
                path: ".".to_string(),
                tag_template: Some("v{{ .Version }}".to_string()),
                nfpms: Some(vec![nfpm_cfg]),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut ctx = Context::new(
            config,
            anodizer_core::context::ContextOptions {
                dry_run: true,
                ..Default::default()
            },
        );
        ctx.template_vars_mut().set("Version", "1.0.0");
        for variant in ["v1", "v3"] {
            ctx.artifacts.add(Artifact {
                kind: ArtifactKind::Binary,
                name: format!("myapp-{variant}"),
                path: std::path::PathBuf::from(format!("dist/myapp-{variant}")),
                target: Some("x86_64-unknown-linux-gnu".to_string()),
                crate_name: "myapp".to_string(),
                metadata: HashMap::from([("amd64_variant".to_string(), variant.to_string())]),
                size: None,
            });
        }

        let rendered = nfpm_yaml_configs_for_crate(&ctx, "myapp").unwrap();
        let yaml_for = |variant: &str| -> String {
            rendered
                .iter()
                .find(|r| r.amd64_variant.as_deref() == Some(variant))
                .unwrap_or_else(|| panic!("a config for {variant}"))
                .yaml
                .clone()
        };
        assert!(
            !yaml_for("v1").contains("arch_variant"),
            "deb block={declares_deb_block}: a baseline amd64 build must stamp no \
             architecture variant:\n{}",
            yaml_for("v1")
        );
        assert!(
            yaml_for("v3").contains("arch_variant: v3"),
            "deb block={declares_deb_block}: an optimized build must stamp its own \
             variant:\n{}",
            yaml_for("v3")
        );
    }
}

/// An unset `id` is `default` within its own crate, so two crates with one
/// unnamed config each pass; a repeated id is refused with a message that
/// says whether it repeats within one crate or across two.
#[test]
fn a_repeated_nfpm_id_is_refused_within_a_crate_and_across_crates() {
    use super::eligibility::validate_unique_config_ids;
    use anodizer_core::config::{CrateConfig, NfpmConfig};

    let krate = |name: &str, ids: &[Option<&str>]| CrateConfig {
        name: name.to_string(),
        nfpms: Some(
            ids.iter()
                .map(|id| NfpmConfig {
                    id: id.map(str::to_string),
                    ..Default::default()
                })
                .collect(),
        ),
        ..Default::default()
    };
    validate_unique_config_ids(&[krate("core", &[None]), krate("app", &[None])]).unwrap();
    validate_unique_config_ids(&[krate("core", &[Some("a")]), krate("app", &[Some("b")])]).unwrap();

    let err =
        |crates: &[CrateConfig]| format!("{:#}", validate_unique_config_ids(crates).unwrap_err());
    assert_eq!(
        err(&[krate("core", &[Some("pkg")]), krate("app", &[Some("pkg")])]),
        "nfpm: duplicate config ID 'pkg' (crates 'core' and 'app'); give each nfpm config a distinct `id`"
    );
    assert_eq!(
        err(&[krate("core", &[Some("pkg"), Some("pkg")])]),
        "nfpm: crate 'core' has more than one nfpm config with id 'pkg'; give each a distinct `id`"
    );
    assert_eq!(
        err(&[krate("core", &[None, None])]),
        "nfpm: crate 'core' has more than one nfpm config without an `id`; give each a distinct `id`"
    );
    assert_eq!(
        err(&[krate("core", &[None, Some("default")])]),
        "nfpm: crate 'core' names an nfpm config id 'default', which crate 'core' gives its \
         config without an `id`; give it another `id`"
    );
    assert_eq!(
        err(&[krate("core", &[Some("default")]), krate("app", &[None])]),
        "nfpm: crate 'core' names an nfpm config id 'default', which crate 'app' gives its \
         config without an `id`; give it another `id`"
    );
    validate_unique_config_ids(&[
        krate("core", &[Some("default")]),
        krate("app", &[Some("b")]),
    ])
    .unwrap();
}

/// The id errors nfpm.md quotes are the lines the check prints, every one of
/// them.
#[test]
fn the_id_errors_quoted_in_the_nfpm_page_are_what_the_check_prints() {
    use super::eligibility::validate_unique_config_ids;
    use anodizer_core::config::{CrateConfig, NfpmConfig};
    use anodizer_core::test_helpers::docs_pages::read_docs_page;

    let krate = |name: &str, ids: &[Option<&str>]| CrateConfig {
        name: name.to_string(),
        nfpms: Some(
            ids.iter()
                .map(|id| NfpmConfig {
                    id: id.map(str::to_string),
                    ..Default::default()
                })
                .collect(),
        ),
        ..Default::default()
    };
    let err =
        |crates: &[CrateConfig]| format!("{:#}", validate_unique_config_ids(crates).unwrap_err());
    let produced = vec![
        err(&[krate("core", &[Some("deb")]), krate("app", &[Some("deb")])]),
        err(&[krate("core", &[None]), krate("app", &[None, None])]),
        err(&[krate("core", &[Some("default")]), krate("app", &[None])]),
    ];
    let page = read_docs_page("packages/nfpm.md");
    let quoted: Vec<String> = page
        .lines()
        .filter(|l| l.starts_with("nfpm: "))
        .map(str::to_string)
        .collect();
    assert_eq!(quoted, produced);
}
