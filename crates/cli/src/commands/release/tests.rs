use super::*;
use anodizer_core::config::{CrateConfig, NightlyConfig, WorkspaceConfig};

// install_verify_gate — proves `anodizer release` actually WIRES
// `run_asset_gate` into `ctx.verify_gate`, not just that
// `run_asset_gate` itself behaves correctly (already covered by
// stage-verify-release's own unit tests). Deleting the
// `install_verify_gate` call at the production call site, or swapping
// it for a decoy, must fail this test.

#[test]
fn install_verify_gate_delegates_to_the_real_asset_gate() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use anodizer_core::config::{
        GitHubUrlsConfig, HumanDuration, RetryConfig, VerifyReleaseConfig,
    };
    use anodizer_core::test_helpers::TestContextBuilder;
    use anodizer_core::test_helpers::scripted_responder::spawn_scripted_responder;

    // A crate with a `release:` block but NO route served for it —
    // every request 404s. If `install_verify_gate` did not wire the
    // real `run_asset_gate` (deleted call, or a decoy always returning
    // `Ok(true)`), this test would observe a passing gate instead of
    // the real gate's `Ok(false)` on a missing release.
    let (addr, _log) = spawn_scripted_responder(Vec::new());
    let base = format!("http://{addr}");

    let krate: CrateConfig = serde_yaml_ng::from_str(
        "name: app\npath: .\ntag_template: \"v{{ .Version }}\"\n\
             release:\n  github: { owner: me, name: repo }\n",
    )
    .expect("valid crate yaml");

    let mut ctx = TestContextBuilder::new()
        .tag("v1.0.0")
        .token(Some("test-token".to_string()))
        .env("ANODIZER_GITHUB_API_BASE", &base)
        .crates(vec![krate])
        .build();
    ctx.config.github_urls = Some(GitHubUrlsConfig {
        api: Some(base.clone()),
        upload: Some(base.clone()),
        download: Some(base),
        skip_tls_verify: None,
    });
    ctx.config.retry = Some(RetryConfig {
        attempts: 1,
        delay: HumanDuration(std::time::Duration::from_millis(1)),
        max_delay: HumanDuration(std::time::Duration::from_millis(1)),
        max_elapsed: None,
    });
    ctx.config.verify_release = VerifyReleaseConfig {
        assert_landing: true,
        enabled: true,
        assert_assets: true,
        glibc_ceiling: None,
        install_smoke: None,
        not_visible: Default::default(),
    };

    assert!(
        ctx.verify_gate.is_none(),
        "baseline: no gate installed before install_verify_gate runs"
    );
    install_verify_gate(&mut ctx);
    let gate = ctx
        .verify_gate
        .clone()
        .expect("install_verify_gate must set ctx.verify_gate");

    let passed = gate(&mut ctx).expect("run_asset_gate does not error on a missing release");
    assert!(
        !passed,
        "a missing GitHub release must fail the real run_asset_gate, proving delegation \
             rather than a stub"
    );
}

#[test]
fn custom_publishers_honor_operator_selection() {
    use anodizer_core::config::PublisherConfig;
    let named = |n: &str| PublisherConfig {
        name: Some(n.to_string()),
        ..Default::default()
    };
    let pubs = vec![named("minio-mirror"), PublisherConfig::default()];
    let log = StageLogger::new("test", Verbosity::Quiet);

    // Empty selectors (the main release job): everything runs.
    let ctx = Context::new(Config::default(), ContextOptions::default());
    assert_eq!(select_custom_publishers(&ctx, &pubs, &log).len(), 2);

    // `--publishers npm` (the npm job): neither custom entry is "npm", so
    // both deselect — the AWS-needing mirror never fires on the npm runner.
    let ctx = Context::new(
        Config::default(),
        ContextOptions {
            publisher_allowlist: vec!["npm".to_string()],
            ..Default::default()
        },
    );
    assert!(select_custom_publishers(&ctx, &pubs, &log).is_empty());

    // `--publishers minio-mirror`: the named entry runs; the nameless one
    // (index label `publisher[1]`) deselects.
    let ctx = Context::new(
        Config::default(),
        ContextOptions {
            publisher_allowlist: vec!["minio-mirror".to_string()],
            ..Default::default()
        },
    );
    let sel = select_custom_publishers(&ctx, &pubs, &log);
    assert_eq!(sel.len(), 1);
    assert_eq!(sel[0].name.as_deref(), Some("minio-mirror"));

    // `--skip minio-mirror`: the named entry deselects; the nameless runs.
    let ctx = Context::new(
        Config::default(),
        ContextOptions {
            skip_stages: vec!["minio-mirror".to_string()],
            ..Default::default()
        },
    );
    let sel = select_custom_publishers(&ctx, &pubs, &log);
    assert_eq!(sel.len(), 1);
    assert!(sel[0].name.is_none());
}

// run_before_hooks — must fire in normal, --split, and --merge modes
// (before-hooks produce INPUTS for build (split) and archive/nfpm (merge)),
// and must skip in --publish-only / --announce-only (those operate on
// already-produced artifacts).

/// Run `run_before_hooks` with a `before:` hook that `touch`es a unique
/// marker file, and report whether the marker was created (i.e. the hook
/// actually executed).
fn before_hook_fired(opts: &ReleaseOpts, skip: &[&str]) -> bool {
    use anodizer_core::config::{HookEntry, HooksConfig, StructuredHook};

    let dir = std::env::temp_dir().join(format!(
        "anodizer-before-hook-{}-{:p}",
        std::process::id(),
        opts as *const _
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let marker = dir.join("fired.marker");
    let _ = std::fs::remove_file(&marker);

    let config = Config {
        before: Some(HooksConfig {
            from_post: false,
            hooks: Some(vec![HookEntry::Structured(StructuredHook {
                cmd: anodizer_core::test_helpers::shell_script::HookShell::on_this_host()
                    .write_literal("fired", &marker),
                ..Default::default()
            })]),
            post: None,
        }),
        ..Default::default()
    };
    let ctx = Context::new(
        config.clone(),
        ContextOptions {
            skip_stages: skip.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        },
    );
    let log = StageLogger::new("test", Verbosity::Quiet);
    run_before_hooks(&ctx, &config, opts, &log).expect("run_before_hooks must not error");

    let fired = marker.exists();
    let _ = std::fs::remove_file(&marker);
    fired
}

#[test]
fn before_hooks_run_in_normal_split_and_merge_modes() {
    // Normal end-to-end run: hooks fire (baseline).
    assert!(
        before_hook_fired(&base_release_opts(), &[]),
        "before-hooks must run in a normal release"
    );

    // --split runs the build stage, which consumes hook-generated inputs
    // (e.g. a generated source file). Hooks MUST fire. This previously
    // FAILED — the old `!opts.split` clause codified the bug.
    let split = ReleaseOpts {
        split: true,
        ..base_release_opts()
    };
    assert!(
        before_hook_fired(&split, &[]),
        "before-hooks must run in --split mode (build consumes their inputs)"
    );

    // --merge runs archive/nfpm, which consume hook-generated inputs (e.g.
    // a generated man page the archive packages). Hooks MUST fire. This
    // previously FAILED — the old `!opts.merge` clause codified the bug.
    let merge = ReleaseOpts {
        merge: true,
        ..base_release_opts()
    };
    assert!(
        before_hook_fired(&merge, &[]),
        "before-hooks must run in --merge mode (archive/nfpm consume their inputs)"
    );
}

#[test]
fn before_hooks_skip_in_publish_only_and_announce_only() {
    // --publish-only operates on already-produced artifacts: no build, no
    // archive, so hook-generated inputs no longer apply.
    let publish_only = ReleaseOpts {
        publish_only: true,
        ..base_release_opts()
    };
    assert!(
        !before_hook_fired(&publish_only, &[]),
        "before-hooks must NOT run in --publish-only mode"
    );

    // --announce-only fires announcers against a finished release only.
    let announce_only = ReleaseOpts {
        announce_only: true,
        ..base_release_opts()
    };
    assert!(
        !before_hook_fired(&announce_only, &[]),
        "before-hooks must NOT run in --announce-only mode"
    );
}

#[test]
fn before_hooks_honor_skip_before() {
    // `--skip before` suppresses the hooks even in a mode that would run
    // them (here, a normal run).
    assert!(
        !before_hook_fired(&base_release_opts(), &["before"]),
        "`--skip before` must suppress before-hooks"
    );
}

fn make_crate(name: &str, deps: Option<Vec<&str>>) -> CrateConfig {
    CrateConfig {
        name: name.to_string(),
        path: ".".to_string(),
        tag_template: Some(format!("{}-v{{{{ .Version }}}}", name)),
        depends_on: deps.map(|d| d.iter().map(|s| s.to_string()).collect()),
        ..Default::default()
    }
}

// Crate selection from tags at HEAD reads every crate's tag FAMILY, so a
// template-less crate is selectable by the `<name>-v` tag it releases under
// and a derived lockstep family selects the whole workspace.

fn family_crate(name: &str, tag_template: Option<&str>) -> CrateConfig {
    CrateConfig {
        name: name.to_string(),
        path: ".".to_string(),
        tag_template: tag_template.map(str::to_string),
        ..Default::default()
    }
}

#[test]
fn a_lockstep_tag_selects_every_crate() {
    let log = StageLogger::new("test", Verbosity::Quiet);
    let lockstep: Vec<CrateConfig> = ["app", "core", "cli"]
        .iter()
        .map(|n| family_crate(n, Some("v{{ Version }}")))
        .collect();
    assert_eq!(
        select_crates_for_tags(&["v0.25.3".to_string()], &lockstep, &log),
        vec!["app".to_string(), "core".to_string(), "cli".to_string()],
        "one shared family: the pushed tag names all of them"
    );

    let template_less: Vec<CrateConfig> = ["app", "core", "cli"]
        .iter()
        .map(|n| family_crate(n, None))
        .collect();
    assert_eq!(
        select_crates_for_tags(&["app-v0.25.3".to_string()], &template_less, &log),
        vec!["app".to_string()],
        "a template-less crate is selected by its `<name>-v` family"
    );
}

/// `anodizer resolve-tag` and `--publish-only` crate selection must answer a
/// tag identically; a second prefix scan with its own fallback is how they
/// once disagreed.
#[test]
fn resolve_tag_command_and_release_selection_agree() {
    use crate::commands::resolve_tag::resolve_owner;

    let lockstep: Vec<CrateConfig> = ["app", "core"]
        .iter()
        .map(|n| family_crate(n, Some("v{{ Version }}")))
        .collect();
    let per_crate = vec![
        family_crate("app", Some("v{{ Version }}")),
        family_crate("vault", Some("vault-v{{ Version }}")),
        family_crate("tools", None),
    ];
    for (crates, tag) in [
        (&lockstep, "v0.25.3"),
        (&per_crate, "v1.0.0"),
        (&per_crate, "vault-v1.0.0"),
        (&per_crate, "tools-v1.0.0"),
        (&per_crate, "nope-1.0.0"),
    ] {
        let owner = resolve_owner(tag, crates).map(|c| c.name.as_str());
        let selected = resolve_tag_to_crates(tag, crates);
        assert_eq!(
            owner,
            selected.first().map(|c| c.name.as_str()),
            "tag '{tag}': resolve-tag and selection disagree"
        );
    }
    assert_eq!(
        resolve_owner("tools-v1.0.0", &per_crate).map(|c| c.name.as_str()),
        Some("tools"),
        "a template-less crate owns its `<name>-v` tag"
    );
}

// resolve_host_targets (--host-targets) — all three config modes

use anodizer_core::config::{BuildConfig, Defaults};

fn build_with_targets(binary: &str, targets: &[&str]) -> BuildConfig {
    BuildConfig {
        binary: Some(binary.to_string()),
        targets: Some(targets.iter().map(|s| s.to_string()).collect()),
        ..Default::default()
    }
}

fn crate_with_builds(name: &str, builds: Vec<BuildConfig>) -> CrateConfig {
    CrateConfig {
        name: name.to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        builds: Some(builds),
        ..Default::default()
    }
}

fn base_release_opts() -> ReleaseOpts {
    ReleaseOpts {
        crate_names: vec![],
        all: false,
        force: false,
        snapshot: false,
        nightly: false,
        dry_run: false,
        clean: false,
        skip: vec![],
        publishers: vec![],
        token: None,
        verbose: false,
        debug: false,
        quiet: false,
        config_override: None,
        parallelism: 1,
        single_target: None,
        targets: None,
        host_targets: false,
        release_notes: None,
        release_notes_tmpl: None,
        workspace: None,
        draft: false,
        release_header: None,
        release_header_tmpl: None,
        release_footer: None,
        release_footer_tmpl: None,
        fail_fast: false,
        split: false,
        merge: false,
        publish_only: false,
        strict: false,
        prepare: false,
        announce_only: false,
        resume_release: false,
        replace_existing: false,
        no_post_publish_poll: false,
        no_gate_submitter: false,
        simulate_failure: vec![],
        show_skipped: false,
        allow_nondeterministic: vec![],
        summary_json: None,
        allow_ai_failure: false,
        allow_snapshot_publish: false,
    }
}

#[test]
fn an_empty_release_footer_file_suppresses_the_attribution() {
    // `--release-footer <empty file>` is the documented opt-out from the
    // default attribution line. The empty file must be written as an explicit empty
    // string: dropping it to `None` would read as "unset" downstream and
    // restore the very footer the operator asked to remove.
    let dir = tempfile::tempdir().unwrap();
    let footer = dir.path().join("footer.md");
    std::fs::write(&footer, "").unwrap();

    let mut config = Config::default();
    let mut opts = base_release_opts();
    opts.release_footer = Some(footer);

    apply_release_meta_overrides(&mut config, &opts).unwrap();

    let resolved = config
        .release
        .as_ref()
        .and_then(|r| r.footer.as_ref())
        .expect("the flag must write a release footer");
    assert!(
        matches!(resolved, anodizer_core::config::ContentSource::Inline(s) if s.is_empty()),
        "expected an explicit empty inline footer, got {resolved:?}"
    );
}

fn host_targets_opts() -> ReleaseOpts {
    ReleaseOpts {
        host_targets: true,
        snapshot: true,
        ..base_release_opts()
    }
}

// A fixed Linux host triple injected into the filter so the per-config-mode
// tests are deterministic regardless of what machine runs them (and never
// race on the process `TARGET`/`GGOOS` env vars `resolve_host_target` reads).
const LINUX_HOST: &str = "x86_64-unknown-linux-gnu";
const MAC_HOST: &str = "aarch64-apple-darwin";
const WINDOWS_HOST: &str = "x86_64-pc-windows-msvc";

/// The mixed-target / linux-host expectation, asserted identically in
/// every config mode: apple AND windows-msvc targets drop (neither
/// cross-builds from a linux host), linux + `*-windows-gnu` stay, and the
/// kept set is written to `opts.targets`. Host is injected (LINUX_HOST)
/// so the assertion holds on any test machine.
fn assert_linux_host_filter(config: &Config, selected: &[String]) {
    let log = StageLogger::new("test", Verbosity::Quiet);
    let mut opts = host_targets_opts();
    apply_host_targets_filter(&mut opts, config, selected, LINUX_HOST, &log).unwrap();
    let kept = opts.targets.expect("host_targets must set opts.targets");
    assert!(
        kept.contains(&"x86_64-unknown-linux-gnu".to_string()),
        "linux target kept: {kept:?}"
    );
    assert!(
        kept.contains(&"x86_64-pc-windows-gnu".to_string()),
        "windows-gnu target kept (cross-buildable via zig MinGW): {kept:?}"
    );
    assert!(
        !kept
            .iter()
            .any(|t| anodizer_core::target::is_windows_msvc(t)),
        "windows-msvc dropped on a non-windows host (needs MSVC SDK): {kept:?}"
    );
    assert!(
        !kept.iter().any(|t| anodizer_core::target::is_darwin(t)),
        "apple targets dropped on a non-apple host: {kept:?}"
    );
}

#[test]
fn host_targets_single_crate_mode() {
    let config = Config {
        project_name: "single".to_string(),
        crates: vec![crate_with_builds(
            "app",
            vec![build_with_targets(
                "app",
                &[
                    "x86_64-unknown-linux-gnu",
                    "x86_64-pc-windows-gnu",
                    "x86_64-apple-darwin",
                    "aarch64-apple-darwin",
                    "x86_64-pc-windows-msvc",
                ],
            )],
        )],
        ..Default::default()
    };
    assert_linux_host_filter(&config, &["app".to_string()]);
}

#[test]
fn host_targets_workspace_lockstep_mode() {
    // Lockstep: per-build `targets` omitted; the shared `defaults.targets`
    // supplies the target union for every crate.
    let mut config = Config {
        project_name: "lockstep".to_string(),
        crates: vec![
            crate_with_builds(
                "a",
                vec![BuildConfig {
                    binary: Some("a".to_string()),
                    ..Default::default()
                }],
            ),
            crate_with_builds(
                "b",
                vec![BuildConfig {
                    binary: Some("b".to_string()),
                    ..Default::default()
                }],
            ),
        ],
        ..Default::default()
    };
    config.defaults = Some(Defaults {
        targets: Some(
            [
                "x86_64-unknown-linux-gnu",
                "x86_64-pc-windows-gnu",
                "x86_64-apple-darwin",
                "aarch64-apple-darwin",
                "x86_64-pc-windows-msvc",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
        ),
        ..Default::default()
    });
    assert_linux_host_filter(&config, &["a".to_string(), "b".to_string()]);
}

#[test]
fn host_targets_workspace_per_crate_mode() {
    // Per-crate: each crate declares its own per-build `targets`. The
    // union across crates is partitioned; apple drops, the rest stays.
    let config = Config {
        project_name: "per-crate".to_string(),
        crates: vec![
            crate_with_builds(
                "linux-svc",
                vec![build_with_targets(
                    "linux-svc",
                    &["x86_64-unknown-linux-gnu", "x86_64-apple-darwin"],
                )],
            ),
            crate_with_builds(
                "win-tool",
                vec![build_with_targets(
                    "win-tool",
                    &[
                        "x86_64-pc-windows-gnu",
                        "x86_64-pc-windows-msvc",
                        "aarch64-apple-darwin",
                    ],
                )],
            ),
        ],
        ..Default::default()
    };
    assert_linux_host_filter(&config, &["linux-svc".to_string(), "win-tool".to_string()]);
}

/// Mixed config (linux + apple + windows-gnu + windows-msvc), asserted on
/// every host. Returns the kept set so each host test asserts its own
/// expectation.
fn run_filter(host: &str) -> Vec<String> {
    let config = Config {
        project_name: "mixed".to_string(),
        crates: vec![crate_with_builds(
            "app",
            vec![build_with_targets(
                "app",
                &[
                    "x86_64-unknown-linux-gnu",
                    "x86_64-pc-windows-gnu",
                    "x86_64-apple-darwin",
                    "aarch64-apple-darwin",
                    "x86_64-pc-windows-msvc",
                ],
            )],
        )],
        ..Default::default()
    };
    let log = StageLogger::new("test", Verbosity::Quiet);
    let mut opts = host_targets_opts();
    apply_host_targets_filter(&mut opts, &config, &["app".to_string()], host, &log).unwrap();
    opts.targets.expect("host_targets must set opts.targets")
}

#[test]
fn host_targets_apple_host_keeps_apple_still_skips_msvc() {
    // A macOS host builds apple + linux + windows-gnu, but windows-msvc
    // still needs a Windows host (the MSVC SDK isn't present on a Mac).
    let kept = run_filter(MAC_HOST);
    assert_eq!(
        kept,
        vec![
            "x86_64-unknown-linux-gnu",
            "x86_64-pc-windows-gnu",
            "x86_64-apple-darwin",
            "aarch64-apple-darwin",
        ],
        "apple host keeps apple but not windows-msvc: {kept:?}"
    );
}

#[test]
fn host_targets_windows_host_keeps_msvc_skips_apple() {
    // A Windows host builds windows-msvc + linux + windows-gnu, but apple
    // still needs a macOS host.
    let kept = run_filter(WINDOWS_HOST);
    assert_eq!(
        kept,
        vec![
            "x86_64-unknown-linux-gnu",
            "x86_64-pc-windows-gnu",
            "x86_64-pc-windows-msvc",
        ],
        "windows host keeps windows-msvc but not apple: {kept:?}"
    );
}

#[test]
fn host_targets_empty_result_bails_apple_only_names_macos() {
    let config = Config {
        project_name: "darwin-only".to_string(),
        crates: vec![crate_with_builds(
            "app",
            vec![build_with_targets(
                "app",
                &["x86_64-apple-darwin", "aarch64-apple-darwin"],
            )],
        )],
        ..Default::default()
    };
    let log = StageLogger::new("test", Verbosity::Quiet);
    let mut opts = host_targets_opts();
    let err = apply_host_targets_filter(&mut opts, &config, &["app".to_string()], LINUX_HOST, &log)
        .expect_err("apple-only config on a linux host must bail");
    let msg = err.to_string();
    assert!(
        msg.contains("none of the 2 configured targets can be built") && msg.contains("macOS host"),
        "empty-result guard names the cause + macOS remedy: {msg}"
    );
}

#[test]
fn host_targets_empty_result_bails_msvc_only_names_windows_not_macos() {
    // A windows-msvc-only config on a linux host must bail naming a
    // Windows host — NOT a hardcoded macOS remedy.
    let config = Config {
        project_name: "msvc-only".to_string(),
        crates: vec![crate_with_builds(
            "app",
            vec![build_with_targets("app", &["x86_64-pc-windows-msvc"])],
        )],
        ..Default::default()
    };
    let log = StageLogger::new("test", Verbosity::Quiet);
    let mut opts = host_targets_opts();
    let err = apply_host_targets_filter(&mut opts, &config, &["app".to_string()], LINUX_HOST, &log)
        .expect_err("msvc-only config on a linux host must bail");
    let msg = err.to_string();
    assert!(
        msg.contains("the one configured target cannot be built")
            && msg.contains("windows-msvc targets require a Windows host"),
        "empty-result guard names the Windows-host constraint: {msg}"
    );
    assert!(
        !msg.contains("macOS"),
        "msvc-only bail must not mention macOS: {msg}"
    );
}

#[test]
fn host_targets_no_builds_is_noop() {
    // A config with no build targets at all leaves opts.targets untouched.
    let config = Config {
        project_name: "no-builds".to_string(),
        crates: vec![CrateConfig {
            name: "lib".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let log = StageLogger::new("test", Verbosity::Quiet);
    let mut opts = host_targets_opts();
    apply_host_targets_filter(&mut opts, &config, &["lib".to_string()], LINUX_HOST, &log).unwrap();
    assert!(
        opts.targets.is_none(),
        "no configured targets => no filter, opts.targets stays None"
    );
}

#[test]
fn test_topo_sort_selected_respects_order() {
    let all = vec![
        make_crate("a", None),
        make_crate("b", Some(vec!["a"])),
        make_crate("c", Some(vec!["b"])),
    ];
    let selected = vec!["c".to_string(), "b".to_string(), "a".to_string()];
    let sorted = topo_sort_selected(&all, &selected);
    assert_eq!(sorted, vec!["a", "b", "c"]);
}

#[test]
fn test_topo_sort_selected_partial() {
    let all = vec![
        make_crate("a", None),
        make_crate("b", Some(vec!["a"])),
        make_crate("c", None),
    ];
    // Only select b and c (not a)
    let selected = vec!["b".to_string(), "c".to_string()];
    let sorted = topo_sort_selected(&all, &selected);
    // b has no selected deps, c has no deps — both should appear
    assert!(sorted.contains(&"b".to_string()));
    assert!(sorted.contains(&"c".to_string()));
    assert!(!sorted.contains(&"a".to_string()));
}

#[test]
fn test_topo_sort_all_selected() {
    let all = vec![
        make_crate("core", None),
        make_crate("lib", Some(vec!["core"])),
        make_crate("cli", Some(vec!["lib", "core"])),
    ];
    let selected: Vec<String> = all.iter().map(|c| c.name.clone()).collect();
    let sorted = topo_sort_selected(&all, &selected);
    let core_pos = sorted.iter().position(|s| s == "core").unwrap();
    let lib_pos = sorted.iter().position(|s| s == "lib").unwrap();
    let cli_pos = sorted.iter().position(|s| s == "cli").unwrap();
    assert!(core_pos < lib_pos);
    assert!(core_pos < cli_pos);
    assert!(lib_pos < cli_pos);
}

/// Verify workspace overlay semantics:
/// - `env` merges additively (workspace env adds to / overrides top-level env)
/// - `signs` replaces top-level signs when workspace has its own
/// - `changelog` replaces top-level changelog when workspace has its own
#[test]
fn test_workspace_overlay_semantics() {
    use anodizer_core::config::{ChangelogConfig, SignConfig};

    // Build a top-level config with env, signs, and changelog
    let mut config = Config {
        project_name: "test".to_string(),
        crates: vec![make_crate("top-crate", None)],
        env: Some(vec![
            "SHARED=from-top".to_string(),
            "TOP_ONLY=top-value".to_string(),
        ]),
        signs: vec![SignConfig {
            cmd: Some("gpg".to_string()),
            ..Default::default()
        }],
        changelog: Some(ChangelogConfig {
            sort: Some("asc".to_string()),
            ..Default::default()
        }),
        workspaces: Some(vec![WorkspaceConfig {
            name: "ws".to_string(),
            crates: vec![make_crate("ws-crate", None)],
            env: Some(vec![
                "SHARED=from-ws".to_string(),
                "WS_ONLY=ws-value".to_string(),
            ]),
            signs: vec![SignConfig {
                cmd: Some("cosign".to_string()),
                ..Default::default()
            }],
            changelog: Some(ChangelogConfig {
                sort: Some("desc".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }]),
        ..Default::default()
    };

    // Apply the overlay using the shared helper
    let ws = config
        .workspaces
        .as_ref()
        .unwrap()
        .iter()
        .find(|w| w.name == "ws")
        .unwrap()
        .clone();
    helpers::apply_workspace_overlay(&mut config, &ws);

    // Verify crates were replaced
    assert_eq!(config.crates.len(), 1);
    assert_eq!(config.crates[0].name, "ws-crate");

    // Verify env merged additively: TOP_ONLY preserved, SHARED and WS_ONLY added from workspace
    let env = config.env.as_ref().unwrap();
    assert!(
        env.contains(&"TOP_ONLY=top-value".to_string()),
        "top-level-only key should be preserved"
    );
    assert!(
        env.contains(&"SHARED=from-ws".to_string()),
        "workspace SHARED entry should be present"
    );
    assert!(
        env.contains(&"WS_ONLY=ws-value".to_string()),
        "workspace-only key should be added"
    );

    // Verify signs were replaced (not merged)
    assert_eq!(config.signs.len(), 1);
    assert_eq!(
        config.signs[0].cmd.as_deref(),
        Some("cosign"),
        "signs should be replaced by workspace"
    );

    // Verify changelog was replaced
    let cl = config.changelog.as_ref().unwrap();
    assert_eq!(
        cl.sort.as_deref(),
        Some("desc"),
        "changelog should be replaced by workspace"
    );
}

// depends_on propagation tests

#[test]
fn test_propagate_dependents_direct() {
    // B depends on A. If A changed, B should be included too.
    let crates = vec![
        make_crate("a", None),
        make_crate("b", Some(vec!["a"])),
        make_crate("c", None),
    ];
    let changed = vec!["a".to_string()];
    let result = propagate_dependents(&crates, changed);
    assert!(result.contains(&"a".to_string()));
    assert!(result.contains(&"b".to_string()));
    assert!(!result.contains(&"c".to_string()));
}

#[test]
fn test_propagate_dependents_transitive() {
    // C depends on B, B depends on A. If A changed, both B and C should be included.
    let crates = vec![
        make_crate("a", None),
        make_crate("b", Some(vec!["a"])),
        make_crate("c", Some(vec!["b"])),
    ];
    let changed = vec!["a".to_string()];
    let result = propagate_dependents(&crates, changed);
    assert!(result.contains(&"a".to_string()));
    assert!(result.contains(&"b".to_string()));
    assert!(result.contains(&"c".to_string()));
}

/// A changed crate pulls in every crate under its tag family, so one run
/// carries the whole shared tag; crates on families of their own stay out.
#[test]
fn a_changed_crate_selects_every_crate_that_shares_its_tag() {
    let log = StageLogger::new("test", Verbosity::Quiet);
    let shared = vec![
        make_crate_with_template("a", "a", "v{{ Version }}"),
        make_crate_with_template("b", "b", "v{{ Version }}"),
        make_crate("c", None),
    ];
    assert_eq!(
        expand_to_shared_tags(&shared, vec!["a".to_string()], &log),
        ["a", "b"]
    );
    assert_eq!(
        expand_to_shared_tags(&shared, vec!["c".to_string()], &log),
        ["c"]
    );
    let own = vec![make_crate("a", None), make_crate("b", None)];
    assert_eq!(
        expand_to_shared_tags(&own, vec!["a".to_string()], &log),
        ["a"]
    );
    assert!(expand_to_shared_tags(&shared, vec![], &log).is_empty());
}

#[test]
fn test_propagate_dependents_no_deps() {
    let crates = vec![make_crate("a", None), make_crate("b", None)];
    let changed = vec!["a".to_string()];
    let result = propagate_dependents(&crates, changed);
    assert_eq!(result, vec!["a".to_string()]);
}

#[test]
fn test_propagate_dependents_preserves_order() {
    let crates = vec![
        make_crate("a", None),
        make_crate("b", Some(vec!["a"])),
        make_crate("c", Some(vec!["a"])),
    ];
    let changed = vec!["a".to_string()];
    let result = propagate_dependents(&crates, changed);
    // a should come first (from original changed), then b and c (propagated, in crate order)
    assert_eq!(result[0], "a");
    assert!(result.contains(&"b".to_string()));
    assert!(result.contains(&"c".to_string()));
}

// CLI flag override tests

#[test]
fn test_draft_flag_sets_release_config_draft() {
    // Start with a config that has no release config
    let mut config = Config {
        project_name: "test".to_string(),
        ..Default::default()
    };
    assert!(config.release.is_none());

    // Simulate what the release command does when --draft is true
    let release = config.release.get_or_insert_with(Default::default);
    release.draft = Some(true);

    assert_eq!(config.release.as_ref().unwrap().draft, Some(true));
}

#[test]
fn test_draft_flag_overrides_existing_config() {
    use anodizer_core::config::ReleaseConfig;

    // Start with a config that has draft=false
    let mut config = Config {
        project_name: "test".to_string(),
        release: Some(ReleaseConfig {
            draft: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };

    // Simulate --draft CLI override
    let release = config.release.get_or_insert_with(Default::default);
    release.draft = Some(true);

    assert_eq!(
        config.release.as_ref().unwrap().draft,
        Some(true),
        "CLI --draft should override config draft=false"
    );
}

// `--prepare` flag

#[test]
fn test_apply_prepare_mode_to_skip_from_empty() {
    let mut skip: Vec<String> = Vec::new();
    apply_prepare_mode_to_skip(&mut skip);
    assert_eq!(
        skip,
        anodizer_core::stages::UPSTREAM_STAGES
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>(),
        "--prepare on empty skip should add the full upstream-touching classification"
    );
    // Check the members that historically leaked upstream from --prepare
    // (docker pushed images, docker-sign pushed signatures, and
    // verify-release fired live API calls against a release --prepare
    // never created) so the shared classification can't silently lose
    // them.
    for stage in ["docker", "docker-sign", "verify-release"] {
        assert!(
            skip.contains(&stage.to_string()),
            "--prepare must skip {stage}"
        );
    }
}

#[test]
fn test_apply_prepare_mode_to_skip_preserves_user_skip() {
    let mut skip = vec!["nfpm".to_string(), "sign".to_string()];
    apply_prepare_mode_to_skip(&mut skip);
    assert!(
        skip.contains(&"nfpm".to_string()) && skip.contains(&"sign".to_string()),
        "existing user skips must be preserved"
    );
    for &stage in anodizer_core::stages::UPSTREAM_STAGES {
        assert!(
            skip.contains(&stage.to_string()),
            "--prepare must add {stage} alongside user skips"
        );
    }
}

#[test]
fn test_apply_prepare_mode_to_skip_composes_with_snapshot_marker() {
    // `--prepare --snapshot` must produce a skip list that includes all
    // network-touching stages, independent of any snapshot-only entries a
    // caller may have pre-added. The augmentation is purely additive —
    // snapshot semantics remain owned by the snapshot flag.
    let mut skip = vec!["sign".to_string()];
    apply_prepare_mode_to_skip(&mut skip);
    for &stage in anodizer_core::stages::UPSTREAM_STAGES {
        assert!(
            skip.iter().any(|s| s == stage),
            "--prepare must add {stage} regardless of snapshot composition"
        );
    }
    assert!(
        skip.iter().any(|s| s == "sign"),
        "user-specified skip survives composition"
    );
}

#[test]
fn test_apply_prepare_mode_to_skip_is_idempotent() {
    let mut skip = vec![
        "release".to_string(),
        "publish".to_string(),
        "blob".to_string(),
    ];
    apply_prepare_mode_to_skip(&mut skip);
    // No duplicates for stages that were pre-populated.
    let release_count = skip.iter().filter(|s| s.as_str() == "release").count();
    let publish_count = skip.iter().filter(|s| s.as_str() == "publish").count();
    let blob_count = skip.iter().filter(|s| s.as_str() == "blob").count();
    assert_eq!(release_count, 1, "no duplicate release");
    assert_eq!(publish_count, 1, "no duplicate publish");
    assert_eq!(blob_count, 1, "no duplicate blob");
    assert!(skip.contains(&"announce".to_string()));
    assert!(skip.contains(&"snapcraft-publish".to_string()));
}

// preflight auto-run gating

#[test]
fn should_run_preflight_default_runs() {
    // No flag set → run. `--publish-only` is intentionally NOT a gate:
    // it is the one mode that actually crosses the one-way doors, so
    // the read-only publisher-state / credential probes must run there
    // by default.
    assert!(should_run_preflight(false, false, false, false));
}

#[test]
fn should_run_preflight_snapshot_skips() {
    assert!(!should_run_preflight(true, false, false, false));
}

#[test]
fn should_run_preflight_dry_run_skips() {
    assert!(!should_run_preflight(false, true, false, false));
}

#[test]
fn should_run_preflight_split_skips() {
    assert!(!should_run_preflight(false, false, true, false));
}

#[test]
fn should_run_preflight_skip_preflight_skips() {
    assert!(!should_run_preflight(false, false, false, true));
}

/// The global `--strict` and `preflight.strict` fold into one effective
/// flag (`Context::preflight_is_strict`): either one turns on strict
/// per-publisher preflight promotion, neither leaves it off. Test it
/// against the real combiner.
#[test]
fn strict_or_config_strict_promotes_preflight_to_strict() {
    let combine = |strict: bool, cfg_strict: bool| {
        let config = Config {
            preflight: anodizer_core::config::PreflightConfig {
                strict: cfg_strict,
                ..Default::default()
            },
            ..Default::default()
        };
        let ctx = Context::new(
            config,
            ContextOptions {
                strict,
                ..Default::default()
            },
        );
        ctx.preflight_is_strict()
    };
    assert!(!combine(false, false));
    assert!(combine(true, false));
    assert!(combine(false, true));
    assert!(combine(true, true));
}

// gate_required_failures

/// Build a `Context` with a `publish_report` containing a single
/// publisher result with the given outcome and `required` flag.
fn ctx_with_report(
    name: &str,
    required: bool,
    outcome: anodizer_core::publish_report::PublisherOutcome,
    opts: ContextOptions,
) -> Context {
    use anodizer_core::publish_report::{PublishReport, PublisherGroup, PublisherResult};

    let mut ctx = Context::new(Config::default(), opts);
    let mut report = PublishReport::default();
    report.results.push(PublisherResult {
        name: name.to_string(),
        group: PublisherGroup::Manager,
        required,
        outcome,
        evidence: None,
        entry_skips: Vec::new(),
        entry_owners: Default::default(),
        crate_name: None,
    });
    ctx.set_publish_report(report);
    ctx
}

#[test]
fn release_exits_nonzero_when_required_publisher_failed() {
    use anodizer_core::publish_report::PublisherOutcome;

    let ctx = ctx_with_report(
        "homebrew",
        true,
        PublisherOutcome::Failed("git push refused".into()),
        ContextOptions::default(),
    );
    let err = gate_required_failures(&ctx).expect_err("must error");
    let msg = format!("{err}");
    assert!(msg.contains("homebrew"), "error names publisher: {msg}");
    assert!(
        msg.contains("required publisher"),
        "error mentions required: {msg}"
    );
}

#[test]
fn release_exits_zero_when_no_required_failures() {
    use anodizer_core::publish_report::{
        PublishReport, PublisherGroup, PublisherOutcome, PublisherResult,
    };

    let mut ctx = Context::new(Config::default(), ContextOptions::default());
    let mut report = PublishReport::default();
    report.results.push(PublisherResult {
        name: "homebrew".to_string(),
        group: PublisherGroup::Manager,
        required: true,
        outcome: PublisherOutcome::Succeeded,
        evidence: None,
        entry_skips: Vec::new(),
        entry_owners: Default::default(),
        crate_name: None,
    });
    // A *non*-required publisher that failed must NOT trip the gate.
    report.results.push(PublisherResult {
        name: "scoop".to_string(),
        group: PublisherGroup::Manager,
        required: false,
        outcome: PublisherOutcome::Failed("network".to_string()),
        evidence: None,
        entry_skips: Vec::new(),
        entry_owners: Default::default(),
        crate_name: None,
    });
    ctx.set_publish_report(report);

    gate_required_failures(&ctx).expect("must succeed");
}

#[test]
fn release_required_failures_gate_skipped_in_snapshot() {
    use anodizer_core::publish_report::PublisherOutcome;

    let opts = ContextOptions {
        snapshot: true,
        ..Default::default()
    };
    let ctx = ctx_with_report(
        "homebrew",
        true,
        PublisherOutcome::Failed("boom".into()),
        opts,
    );
    // Snapshot mode skips the gate (defense-in-depth — publishers
    // shouldn't run in snapshot mode at all).
    gate_required_failures(&ctx).expect("snapshot must short-circuit gate");
}

#[test]
fn release_required_failures_gate_skipped_in_dry_run() {
    use anodizer_core::publish_report::PublisherOutcome;

    let opts = ContextOptions {
        dry_run: true,
        ..Default::default()
    };
    let ctx = ctx_with_report(
        "homebrew",
        true,
        PublisherOutcome::Failed("boom".into()),
        opts,
    );
    gate_required_failures(&ctx).expect("dry-run must short-circuit gate");
}

#[test]
fn release_required_failures_counts_rollback_failed() {
    use anodizer_core::publish_report::PublisherOutcome;

    // A rolled-back-failed required publisher leaves the operator
    // with a half-published release — must also produce non-zero exit.
    let ctx = ctx_with_report(
        "homebrew",
        true,
        PublisherOutcome::RollbackFailed("manual cleanup required".into()),
        ContextOptions::default(),
    );
    let err = gate_required_failures(&ctx).expect_err("rollback-failed must error");
    let msg = format!("{err}");
    assert!(msg.contains("homebrew"), "names publisher: {msg}");
}

#[test]
fn release_exits_nonzero_when_required_publisher_blocked_by_verify_gate() {
    use anodizer_core::publish_report::{PublisherOutcome, SkipReason};

    // A transient verify-gate error/false-return blocks a REQUIRED
    // submitter (e.g. cargo on the OIDC leg) before it ever dispatches.
    // Skipped(_) is never is_required_release_failure(), so without the
    // dedicated blocked-names check this would exit 0 on an unpublished
    // required registry.
    let ctx = ctx_with_report(
        "cargo",
        true,
        PublisherOutcome::Skipped(SkipReason::VerifyGateBlocked),
        ContextOptions::default(),
    );
    let err = gate_required_failures(&ctx)
        .expect_err("a required publisher blocked by the verify gate must error");
    let msg = format!("{err}");
    assert!(msg.contains("cargo"), "error names publisher: {msg}");
    assert!(
        msg.contains("verify-release"),
        "error names the verify-release gate: {msg}"
    );
}

#[test]
fn release_required_failures_ignores_optional_publisher_blocked_by_verify_gate() {
    use anodizer_core::publish_report::{PublisherOutcome, SkipReason};

    let ctx = ctx_with_report(
        "chocolatey",
        false,
        PublisherOutcome::Skipped(SkipReason::VerifyGateBlocked),
        ContextOptions::default(),
    );
    gate_required_failures(&ctx).expect("an optional blocked publisher must not gate");
}

#[test]
fn release_required_failures_ignored_when_not_required() {
    use anodizer_core::publish_report::PublisherOutcome;

    // `required: false` + Failed must NOT trip the gate.
    let ctx = ctx_with_report(
        "scoop",
        false,
        PublisherOutcome::Failed("boom".into()),
        ContextOptions::default(),
    );
    gate_required_failures(&ctx).expect("optional failure must not gate");
}

#[test]
fn release_required_failures_noop_without_report() {
    // No publish_report on the context at all (publish stage didn't
    // run, e.g. preflight-only) → gate is a no-op.
    let ctx = Context::new(Config::default(), ContextOptions::default());
    gate_required_failures(&ctx).expect("missing report must short-circuit");
}

#[test]
fn release_exits_nonzero_when_required_snapcraft_publish_failed() {
    // A snapcraft config that opts in via `required: true` must abort
    // the pipeline exit gate exactly like any other required publisher
    // — the same generic mechanism `SnapcraftConfig.required` wires
    // into via `derive_snapcraft_required`.
    use anodizer_core::publish_report::PublisherOutcome;

    let ctx = ctx_with_report(
        "snapcraft",
        true,
        PublisherOutcome::Failed("store rejected upload: dedup collision".into()),
        ContextOptions::default(),
    );
    let err = gate_required_failures(&ctx).expect_err("must error");
    let msg = format!("{err}");
    assert!(msg.contains("snapcraft"), "error names publisher: {msg}");
}

// apply_nightly_template_vars
//
// Nightly: `tag_name` accepts template syntax (e.g.
// `nightly-{{ .Version }}`) and is rendered AFTER `Version` /
// `RawVersion` / `IsNightly` are populated, so user templates that
// reference those vars resolve to the nightly-overridden values.

fn make_nightly_log() -> StageLogger {
    StageLogger::new("test-nightly", anodizer_core::log::Verbosity::Quiet)
}

/// Shared scaffolding for the `apply_nightly_template_vars` tests:
/// `project_name="myproj"` config (with the caller-supplied
/// `tag_name`, or no `nightly` block at all when `tag_name` is
/// `None`), a fresh `Context`, and `Version` / `ProjectName` /
/// `ShortCommit` pre-populated (the default version_template
/// references `ShortCommit`).
fn setup_nightly_ctx(tag_name: Option<&str>, version: &str) -> (Config, Context) {
    let config = Config {
        project_name: "myproj".to_string(),
        nightly: tag_name.map(|t| NightlyConfig {
            tag_name: Some(t.to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut ctx = Context::new(
        config.clone(),
        ContextOptions {
            nightly: true,
            ..Default::default()
        },
    );
    ctx.template_vars_mut().set("Version", version);
    ctx.template_vars_mut().set("ProjectName", "myproj");
    ctx.template_vars_mut().set("ShortCommit", "abc123d");
    (config, ctx)
}

/// Two tracks so the seeded `Tag` has a family to belong to.
fn nightly_tracks() -> Vec<CrateConfig> {
    let track = |name: &str, tmpl: &str| CrateConfig {
        name: name.to_string(),
        path: ".".to_string(),
        tag_template: Some(tmpl.to_string()),
        ..Default::default()
    };
    vec![
        track("app", "v{{ Version }}"),
        track("operator", "operator-v{{ Version }}"),
    ]
}

/// `Tag` arrives holding the BASE tag the nightly version was derived FROM.
/// Leaving it there makes every pre-release stage — archive names, blob
/// directories, the release header — name the PREVIOUS release.
#[test]
fn nightly_renders_tag_as_the_minted_tag() {
    let (mut config, mut ctx) = setup_nightly_ctx(None, "1.2.3");
    config.crates = nightly_tracks();
    ctx.config = config.clone();
    ctx.template_vars_mut().set("Tag", "v1.2.3");
    apply_nightly_template_vars(&mut ctx, &config, &make_nightly_log()).unwrap();
    assert_eq!(
        ctx.template_vars().get("Tag").map(String::as_str),
        Some("v1.2.4-abc123d-nightly"),
        "`Tag` must name the tag this nightly release is created on",
    );
}

/// The same seed on a SINGLE-family workspace — one crate, one track, which is
/// what anodizer and every lockstep repo actually are. The two-family test above
/// cannot catch a seed that only works because a family prefix was there to
/// scope it.
#[test]
fn nightly_renders_tag_as_the_minted_tag_single_family() {
    let (mut config, mut ctx) = setup_nightly_ctx(None, "1.2.3");
    config.crates = vec![CrateConfig {
        name: "app".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ Version }}".to_string()),
        ..Default::default()
    }];
    ctx.config = config.clone();
    ctx.template_vars_mut().set("Tag", "v1.2.3");
    apply_nightly_template_vars(&mut ctx, &config, &make_nightly_log()).unwrap();
    assert_eq!(
        ctx.template_vars().get("Tag").map(String::as_str),
        Some("v1.2.4-abc123d-nightly"),
    );
}

/// A single-family workspace takes `nightly.tag_name` VERBATIM: there is no
/// sibling track to disambiguate from, so prefixing it would invent a tag no
/// other command looks for.
#[test]
fn nightly_tag_name_renders_tag_as_the_rolling_tag_single_family() {
    let (mut config, mut ctx) = setup_nightly_ctx(Some("edge"), "1.2.3");
    config.crates = vec![CrateConfig {
        name: "app".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ Version }}".to_string()),
        ..Default::default()
    }];
    ctx.config = config.clone();
    ctx.template_vars_mut().set("Tag", "v1.2.3");
    apply_nightly_template_vars(&mut ctx, &config, &make_nightly_log()).unwrap();
    assert_eq!(
        ctx.template_vars().get("Tag").map(String::as_str),
        Some("edge"),
    );
}

/// With `nightly.tag_name` set the release is created on the rolling tag, so
/// `{{ Tag }}` must be that tag — scoped to the covered crate's own family.
#[test]
fn nightly_tag_name_renders_tag_as_the_rolling_tag() {
    let (mut config, mut ctx) = setup_nightly_ctx(Some("edge"), "1.2.3");
    config.crates = nightly_tracks();
    ctx.config = config.clone();
    ctx.template_vars_mut().set("Tag", "v1.2.3");
    apply_nightly_template_vars(&mut ctx, &config, &make_nightly_log()).unwrap();
    assert_eq!(
        ctx.template_vars().get("Tag").map(String::as_str),
        Some("vedge"),
    );

    let (mut config, mut ctx) = setup_nightly_ctx(Some("edge"), "1.2.3");
    config.crates = nightly_tracks();
    ctx.config = config.clone();
    ctx.options.selected_crates = vec!["operator".to_string()];
    apply_nightly_template_vars(&mut ctx, &config, &make_nightly_log()).unwrap();
    assert_eq!(
        ctx.template_vars().get("Tag").map(String::as_str),
        Some("operator-vedge"),
        "the covered crate decides the family the run-wide tag belongs to",
    );
}

/// `nightly.name_template` likewise belongs to the release stage. `ReleaseName`
/// was written here and read nowhere.
#[test]
fn nightly_does_not_set_a_release_name_var() {
    let (config, mut ctx) = setup_nightly_ctx(None, "1.2.3");
    apply_nightly_template_vars(&mut ctx, &config, &make_nightly_log()).unwrap();
    assert_eq!(ctx.template_vars().get("ReleaseName"), None);
}

#[test]
fn nightly_default_version_uses_incpatch_and_short_commit() {
    let (config, mut ctx) = setup_nightly_ctx(None, "1.2.3");
    apply_nightly_template_vars(&mut ctx, &config, &make_nightly_log()).unwrap();
    assert_eq!(
        ctx.template_vars().get("Version").map(String::as_str),
        Some("1.2.4-abc123d-nightly"),
        "GR-default nightly version: incpatch(1.2.3)-abc123d-nightly",
    );
    assert_eq!(
        ctx.template_vars().get("RawVersion").map(String::as_str),
        Some("1.2.4-abc123d-nightly"),
    );
}

#[test]
fn nightly_version_template_user_override() {
    let config = Config {
        project_name: "myproj".to_string(),
        nightly: Some(NightlyConfig {
            version_template: Some("{{ Version }}-edge-{{ ShortCommit }}".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut ctx = Context::new(config.clone(), ContextOptions::default());
    ctx.template_vars_mut().set("Version", "2.0.0");
    ctx.template_vars_mut().set("ProjectName", "myproj");
    ctx.template_vars_mut().set("ShortCommit", "deadbee");
    apply_nightly_template_vars(&mut ctx, &config, &make_nightly_log()).unwrap();
    assert_eq!(
        ctx.template_vars().get("Version").map(String::as_str),
        Some("2.0.0-edge-deadbee"),
    );
}

#[test]
fn nightly_version_template_supports_nightly_build_and_base() {
    // nushell-style: <base>-nightly.<build>+<sha6>. NightlyBuild + Base
    // are set by populate_git_vars in production; set here
    // directly to prove the template references resolve.
    let config = Config {
        project_name: "myproj".to_string(),
        nightly: Some(NightlyConfig {
            version_template: Some(
                "{{ .Base }}-nightly.{{ .NightlyBuild }}+{{ .ShortCommit }}".to_string(),
            ),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut ctx = Context::new(config.clone(), ContextOptions::default());
    ctx.template_vars_mut().set("Version", "0.103.0");
    ctx.template_vars_mut().set("Base", "0.103.0");
    // set_structured takes a serde_json::Value (converted to tera::Value
    // at render time by the engine adapter); a numeric injection here
    // matches populate_git_vars' own Value::Number injection shape.
    ctx.template_vars_mut()
        .set_structured("NightlyBuild", serde_json::Value::from(42u64));
    ctx.template_vars_mut().set("ProjectName", "myproj");
    ctx.template_vars_mut().set("ShortCommit", "a1b2c3");
    apply_nightly_template_vars(&mut ctx, &config, &make_nightly_log()).unwrap();
    assert_eq!(
        ctx.template_vars().get("Version").map(String::as_str),
        Some("0.103.0-nightly.42+a1b2c3"),
    );
}

// map_head_tags_to_crates unit tests

fn make_log() -> StageLogger {
    StageLogger::new(
        "test",
        anodizer_core::log::Verbosity::from_flags(true, false, false),
    )
}

#[test]
fn map_head_tags_empty_returns_empty() {
    // No tags at HEAD → empty selection.
    let crates = vec![make_crate("app", None)];
    let log = make_log();
    // Simulate get_tags_at_head returning empty by calling with an empty list.
    // The core matching logic is exercised directly.
    let head_tags: &[String] = &[];
    let selected = run_tag_mapping(&crates, head_tags);
    assert!(selected.is_empty(), "no tags → empty selection");
    let _ = log;
}

#[test]
fn map_head_tags_single_tag_matches_single_crate() {
    let crates = vec![
        make_crate_with_template("core", "crates/core", "core-v{{ .Version }}"),
        make_crate_with_template("cli", "crates/cli", "v{{ .Version }}"),
    ];
    let head_tags = vec!["core-v1.2.3".to_string()];
    let selected = run_tag_mapping(&crates, &head_tags);
    assert_eq!(selected, vec!["core"]);
}

#[test]
fn map_head_tags_multiple_tags_maps_multiple_crates() {
    let crates = vec![
        make_crate_with_template("core", "crates/core", "core-v{{ .Version }}"),
        make_crate_with_template("cli", "crates/cli", "v{{ .Version }}"),
    ];
    let head_tags = vec!["core-v1.2.3".to_string(), "v1.2.3".to_string()];
    let selected = run_tag_mapping(&crates, &head_tags);
    assert!(selected.contains(&"core".to_string()));
    assert!(selected.contains(&"cli".to_string()));
    assert_eq!(selected.len(), 2);
}

#[test]
fn map_head_tags_longer_prefix_wins() {
    // "core-v" is more specific than "v"; only "core" should match.
    let crates = vec![
        make_crate_with_template("app", ".", "v{{ .Version }}"),
        make_crate_with_template("core", "crates/core", "core-v{{ .Version }}"),
    ];
    let head_tags = vec!["core-v0.5.0".to_string()];
    let selected = run_tag_mapping(&crates, &head_tags);
    assert_eq!(selected, vec!["core"], "longer prefix must win");
}

#[test]
fn map_head_tags_topo_sort_respects_depends_on() {
    // core → cli; both tags present; cli depends on core.
    // After topo_sort_selected, core must come before cli.
    let all = vec![
        make_crate_with_template("core", "crates/core", "core-v{{ .Version }}"),
        CrateConfig {
            name: "cli".to_string(),
            path: "crates/cli".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            depends_on: Some(vec!["core".to_string()]),
            ..Default::default()
        },
    ];
    let head_tags = vec!["v1.0.0".to_string(), "core-v1.0.0".to_string()];
    let selected = run_tag_mapping(&all, &head_tags);
    // Both should be selected.
    assert!(selected.contains(&"core".to_string()));
    assert!(selected.contains(&"cli".to_string()));
    let sorted = topo_sort_selected(&all, &selected);
    let core_pos = sorted.iter().position(|s| s == "core").unwrap();
    let cli_pos = sorted.iter().position(|s| s == "cli").unwrap();
    assert!(
        core_pos < cli_pos,
        "core must come before cli in topo order; got: {:?}",
        sorted
    );
}

#[test]
fn map_head_tags_lockstep_shared_template_selects_every_crate() {
    // Lockstep workspace: every crate shares `v{{ Version }}`, so the
    // single pushed tag `v1.0.0` matches them all with an equal-length
    // prefix. The publisher-owning binary crate is declared LAST, after a
    // library crate with no publisher block — the exact shape of
    // anodizer's own `.anodizer.yaml` (anodizer-core first, the `anodizer`
    // bin with scoop/chocolatey/winget/aur/nix last). Selecting only the
    // first-declared crate silently dropped the bin crate, no-op'ing every
    // artifact publisher. The whole tier must be selected.
    let all = vec![
        make_crate_with_template("anodizer-core", "crates/core", "v{{ .Version }}"),
        make_crate_with_template(
            "anodizer-stage-build",
            "crates/stage-build",
            "v{{ .Version }}",
        ),
        make_crate_with_template("anodizer", "crates/cli", "v{{ .Version }}"),
    ];
    let head_tags = vec!["v1.0.0".to_string()];
    let selected = run_tag_mapping(&all, &head_tags);
    assert!(
        selected.contains(&"anodizer".to_string()),
        "the publisher-owning bin crate must be selected; got: {selected:?}"
    );
    assert_eq!(
        selected.len(),
        3,
        "every lockstep crate sharing the tag must be selected; got: {selected:?}"
    );
}

#[test]
fn resolve_tag_to_crates_longer_prefix_tier_wins_exclusively() {
    // Distinct per-crate tags (independent-version workspace mode) must
    // NOT regress: a `core-v` crate (prefix len 6) wins exclusively over a
    // `v` sibling (len 1) for the tag `core-v0.5.0`, because the shorter
    // prefix is a different tier — only the longest-prefix tier is returned.
    let crates = vec![
        make_crate_with_template("app", ".", "v{{ .Version }}"),
        make_crate_with_template("core", "crates/core", "core-v{{ .Version }}"),
    ];
    let names: Vec<&str> = resolve_tag_to_crates("core-v0.5.0", &crates)
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(names, vec!["core"], "only the longest-prefix tier matches");
}

#[test]
fn map_head_tags_unrecognized_tag_is_ignored() {
    let crates = vec![make_crate_with_template("app", ".", "v{{ .Version }}")];
    let head_tags = vec!["nightly-20260527".to_string(), "v2.0.0".to_string()];
    let selected = run_tag_mapping(&crates, &head_tags);
    // nightly tag doesn't match any prefix → only "app" from v2.0.0.
    assert_eq!(selected, vec!["app"]);
}

#[test]
fn map_head_tags_no_tags_at_head_is_noop() {
    let crates = vec![make_crate_with_template("app", ".", "v{{ .Version }}")];
    let head_tags: Vec<String> = vec![];
    let selected = run_tag_mapping(&crates, &head_tags);
    assert!(selected.is_empty(), "no tags → no-op, empty selection");
}

/// Helper: drive the PRODUCTION selection pipeline
/// (`select_crates_for_head_tags` — filter + tag→crate mapping, the whole
/// body of `map_head_tags_to_crates` minus only the `git::get_tags_at_head_in(repo_root)`
/// read). Tests pass a fixed tag list the way the wrapper would after reading
/// HEAD, so dropping the ignore/nightly filter from the production wiring
/// fails these tests.
fn run_tag_mapping(crates: &[CrateConfig], head_tags: &[String]) -> Vec<String> {
    let log = StageLogger::new("test", Verbosity::Quiet);
    select_crates_for_head_tags(head_tags, crates, None, &log)
}

#[test]
fn map_head_tags_stranded_nightly_tags_never_drive_selection() {
    // Stranded per-crate nightly tags at HEAD (failed nightly run) must not
    // scope a stable release to just those crates — with only nightly tags
    // present the selection is EMPTY (release no-op), not operator+csi.
    let crates = vec![
        make_crate_with_template("cfgd", ".", "v{{ .Version }}"),
        make_crate_with_template("operator", "crates/operator", "operator-v{{ .Version }}"),
        make_crate_with_template("csi", "crates/csi", "csi-v{{ .Version }}"),
    ];
    let head_tags = vec![
        "operator-v0.5.1-9a0d7ed0-nightly".to_string(),
        "csi-v0.5.1-9a0d7ed0-nightly".to_string(),
    ];
    assert!(run_tag_mapping(&crates, &head_tags).is_empty());

    // A real stable tag alongside the stranded ones selects normally.
    let head_tags = vec![
        "operator-v0.5.1-9a0d7ed0-nightly".to_string(),
        "v0.6.0".to_string(),
    ];
    assert_eq!(run_tag_mapping(&crates, &head_tags), vec!["cfgd"]);
}

fn make_crate_with_template(name: &str, path: &str, template: &str) -> CrateConfig {
    CrateConfig {
        name: name.to_string(),
        path: path.to_string(),
        tag_template: Some(template.to_string()),
        ..Default::default()
    }
}

// project_root resolution

/// `resolve_project_root` must return the parent of a normal config
/// path so repo-relative file lookups resolve against the repo root
/// even when anodizer is invoked from a sibling directory with
/// `--config=<repo>/anodizer.yaml`.
#[test]
fn resolve_project_root_uses_config_parent() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let repo_dir = tmp.path().join("repo");
    std::fs::create_dir_all(&repo_dir).expect("create repo dir");
    let cfg_path = repo_dir.join("anodizer.yaml");
    std::fs::write(&cfg_path, "project_name: x\n").expect("write config");

    let resolved = resolve_project_root(&cfg_path).expect("project_root resolved");
    let expected = dunce::canonicalize(&repo_dir).expect("canonicalize repo dir");
    assert_eq!(resolved, expected);
}

/// A bare file name is the current directory, the directory a `-f` run
/// enters before any command runs.
#[test]
fn resolve_project_root_reads_a_bare_filename_as_the_current_directory() {
    let resolved =
        resolve_project_root(std::path::Path::new("anodizer.yaml")).expect("project_root resolved");
    let cwd = std::env::current_dir().expect("current dir");
    assert_eq!(resolved, dunce::canonicalize(&cwd).unwrap_or(cwd));
}

/// `build_context_options` must return the `project_root` it was
/// handed verbatim onto `ContextOptions` so downstream stages that
/// resolve paths relative to the project root (e.g. the cargo
/// publisher's `target/` resolution, snapcraft icon paths) see the
/// real root rather than a hard-coded `None`.
#[test]
fn build_context_options_propagates_project_root() {
    let opts = base_release_opts();
    let root = std::path::PathBuf::from("/tmp/example-project");
    let ctx_opts = build_context_options(
        &opts,
        vec![],
        vec![],
        vec![],
        vec![],
        Some(root.clone()),
        None,
    );
    assert_eq!(
        ctx_opts.project_root,
        Some(root),
        "project_root must flow through build_context_options into ContextOptions"
    );
}

// validate_strict_vs_allowlist

#[test]
fn validate_strict_alone_is_ok() {
    let opts = ReleaseOpts {
        strict: true,
        ..base_release_opts()
    };
    assert!(validate_strict_vs_allowlist(&opts).is_ok());
}

#[test]
fn validate_strict_with_allowlist_is_mutually_exclusive_error() {
    let opts = ReleaseOpts {
        strict: true,
        allow_nondeterministic: vec!["sbom=flaky".to_string()],
        ..base_release_opts()
    };
    let err = validate_strict_vs_allowlist(&opts).unwrap_err().to_string();
    assert!(
        err.contains("mutually exclusive"),
        "must reject --strict + --allow-nondeterministic, got: {err}"
    );
}

#[test]
fn validate_allowlist_without_strict_is_ok() {
    let opts = ReleaseOpts {
        strict: false,
        allow_nondeterministic: vec!["sbom=flaky".to_string()],
        ..base_release_opts()
    };
    assert!(validate_strict_vs_allowlist(&opts).is_ok());
}

// parse_allow_nondeterministic

#[test]
fn parse_allow_nondeterministic_splits_name_and_reason() {
    let got = parse_allow_nondeterministic(&["sbom=upstream timestamp".to_string()]).unwrap();
    assert_eq!(
        got,
        vec![("sbom".to_string(), "upstream timestamp".to_string())]
    );
}

#[test]
fn parse_allow_nondeterministic_preserves_equals_in_reason() {
    // Only the FIRST `=` splits name from reason.
    let got = parse_allow_nondeterministic(&["docker=a=b reason".to_string()]).unwrap();
    assert_eq!(got, vec![("docker".to_string(), "a=b reason".to_string())]);
}

#[test]
fn parse_allow_nondeterministic_missing_equals_errors() {
    let err = parse_allow_nondeterministic(&["sbom".to_string()])
        .unwrap_err()
        .to_string();
    assert!(err.contains("must be NAME=REASON"));
}

#[test]
fn parse_allow_nondeterministic_empty_reason_errors() {
    let err = parse_allow_nondeterministic(&["sbom=   ".to_string()])
        .unwrap_err()
        .to_string();
    assert!(err.contains("reason cannot be empty"));
}

#[test]
fn parse_allow_nondeterministic_empty_input_yields_empty_vec() {
    assert!(parse_allow_nondeterministic(&[]).unwrap().is_empty());
}

// compute_skip_stages

#[test]
fn compute_skip_stages_merges_workspace_skip_without_duplicates() {
    let got = compute_skip_stages(
        vec!["docker".to_string()],
        &["docker".to_string(), "msi".to_string()],
        false,
    );
    assert_eq!(got, vec!["docker".to_string(), "msi".to_string()]);
}

#[test]
fn compute_skip_stages_snapshot_adds_upload_stages_and_announce() {
    let got = compute_skip_stages(vec![], &[], true);
    for stage in SNAPSHOT_AUTO_SKIP {
        assert!(
            got.contains(&stage.to_string()),
            "snapshot must auto-skip {stage}, got: {got:?}"
        );
    }
}

/// The snapshot auto-skip set is a deliberate NARROWING of
/// `UPSTREAM_STAGES` (see the const's doc for why the remaining
/// upstream stages self-gate); it must never contain a stage the
/// upstream classification doesn't — that would mean an auto-skip
/// entry with no upstream classification backing it.
#[test]
fn snapshot_auto_skip_is_subset_of_upstream_stages() {
    for stage in SNAPSHOT_AUTO_SKIP {
        assert!(
            anodizer_core::stages::UPSTREAM_STAGES.contains(stage),
            "SNAPSHOT_AUTO_SKIP entry '{stage}' is not an UPSTREAM_STAGES member"
        );
    }
}

#[test]
fn compute_skip_stages_skipping_publish_implies_announce() {
    let got = compute_skip_stages(vec!["publish".to_string()], &[], false);
    let ctx = Context::new(
        anodizer_core::config::Config::default(),
        anodizer_core::context::ContextOptions {
            skip_stages: got,
            ..Default::default()
        },
    );
    for implied in [
        "announce",
        anodizer_core::context::CUSTOM_PUBLISHERS,
        anodizer_core::context::MILESTONE_CLOSE,
    ] {
        assert!(
            ctx.should_skip(implied),
            "skipping publish must imply skipping {implied}"
        );
    }
}

#[test]
fn compute_skip_stages_no_signals_is_passthrough() {
    let got = compute_skip_stages(vec!["msi".to_string()], &[], false);
    assert_eq!(got, vec!["msi".to_string()]);
}

// crate-universe selection boundary

/// `--crate X` / `--all` resolve against `Config::crate_universe` — a
/// workspace-only crate must be selectable exactly like a top-level one.
#[test]
fn selection_universe_unions_top_level_and_workspace_crates() {
    let config = Config {
        crates: vec![make_crate("top", None)],
        workspaces: Some(vec![WorkspaceConfig {
            crates: vec![make_crate("ws_a", None), make_crate("ws_b", None)],
            ..Default::default()
        }]),
        ..Default::default()
    };
    let names: Vec<&str> = config
        .crate_universe()
        .into_iter()
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(names, vec!["top", "ws_a", "ws_b"]);
}

#[test]
fn selection_universe_dedupes_by_name_keeping_top_level() {
    let config = Config {
        crates: vec![make_crate("dup", None)],
        workspaces: Some(vec![WorkspaceConfig {
            crates: vec![make_crate("dup", None), make_crate("unique", None)],
            ..Default::default()
        }]),
        ..Default::default()
    };
    let names: Vec<&str> = config
        .crate_universe()
        .into_iter()
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(names, vec!["dup", "unique"]);
}

// resolve_tag_to_crates (lockstep tie-tier + per-crate prefix resolution)

fn tagged_crate(name: &str, template: &str) -> CrateConfig {
    CrateConfig {
        name: name.to_string(),
        path: ".".to_string(),
        tag_template: Some(template.to_string()),
        ..Default::default()
    }
}

/// Map a resolved tie-tier to its crate names for assertion.
fn resolved_names<'a>(tag: &str, crates: &'a [CrateConfig]) -> Vec<&'a str> {
    resolve_tag_to_crates(tag, crates)
        .iter()
        .map(|c| c.name.as_str())
        .collect()
}

#[test]
fn resolve_tag_to_crate_single_crate_v_prefix() {
    let crates = vec![tagged_crate("app", "v{{ .Version }}")];
    assert_eq!(resolved_names("v1.2.3", &crates), vec!["app"]);
}

#[test]
fn resolve_tag_to_crate_longest_prefix_wins_over_sibling() {
    // `core-v` must win over the shorter `v` for tag `core-v0.1.0`.
    let crates = vec![
        tagged_crate("base", "v{{ .Version }}"),
        tagged_crate("core", "core-v{{ .Version }}"),
    ];
    assert_eq!(resolved_names("core-v0.1.0", &crates), vec!["core"]);
}

#[test]
fn resolve_tag_to_crate_non_numeric_remainder_does_not_match() {
    let crates = vec![tagged_crate("app", "v{{ .Version }}")];
    // `vendor-branch` shares the `v` prefix but the remainder isn't a version.
    assert!(resolve_tag_to_crates("vendor-branch", &crates).is_empty());
}

#[test]
fn resolve_tag_to_crate_unmatched_prefix_is_none() {
    let crates = vec![tagged_crate("core", "core-v{{ .Version }}")];
    assert!(resolve_tag_to_crates("cli-v1.0.0", &crates).is_empty());
}

/// A `dist/` holding only the files the run itself writes before any stage
/// produces an artifact is what a refused run leaves behind; a retry must
/// pass the gate without `--clean`.
#[test]
fn dist_holding_only_its_own_bookkeeping_passes_the_dist_gate() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let dist = tmp.path().join("dist");
    std::fs::create_dir_all(&dist).unwrap();
    // Spelled out rather than read from `RUN_BOOKKEEPING_FILES`, so a
    // shrunken set fails this test instead of shrinking the fixture with it.
    for name in ["config.yaml", "release-notes.md", "matrix.json"] {
        std::fs::write(dist.join(name), "x").unwrap();
    }
    let config = Config {
        dist,
        ..Default::default()
    };
    let log = StageLogger::new("test", Verbosity::Quiet);
    enforce_dist_state(&config, &base_release_opts(), &log).unwrap();
}

/// `--clean` empties dist but keeps each run's record directory, in both
/// layouts: a re-run uploads only what a failed run left missing, and the
/// earlier record is what lets a rollback still find the rest.
#[test]
fn clean_keeps_the_run_records_and_removes_everything_else() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let dist = tmp.path().join("dist");
    let write = |rel: &str| {
        let path = dist.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "x").unwrap();
    };
    for rel in [
        "artifacts.json",
        "app.tar.gz",
        "linux/app",
        "run-v1.0.0/report.json",
        "run-v1.0.0/rollback.json",
        "run-v1.0.0/summary.json",
        "run-v1.0.0/app.tar.gz",
        "run-v1.0.0/logs/publish.log",
        "run-v0.9.0/app.tar.gz",
        "run-local/report.json",
        "core/core.tar.gz",
        "core/run-core-v1.0.0/report.json",
        "core/run-core-v1.0.0/core.tar.gz",
        "core/run-core-v0.9.0/notes.txt",
        "api/run-api-v1.0.0/notes.txt",
        "runner/notes.txt",
    ] {
        write(rel);
    }
    let config = Config {
        dist: dist.clone(),
        ..Default::default()
    };
    let log = StageLogger::new("test", Verbosity::Quiet);
    let mut opts = base_release_opts();
    opts.clean = true;
    enforce_dist_state(&config, &opts, &log).unwrap();

    let mut left: Vec<String> = Vec::new();
    let mut stack = vec![dist.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            if entry.path().is_dir() {
                stack.push(entry.path());
            } else {
                let rel = entry.path().strip_prefix(&dist).unwrap().to_path_buf();
                left.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    left.sort();
    assert_eq!(
        left,
        [
            "core/run-core-v1.0.0/report.json",
            "run-v1.0.0/report.json",
            "run-v1.0.0/rollback.json",
            "run-v1.0.0/summary.json",
        ]
    );
    assert!(!dist.join("linux").exists());
    assert!(
        !dist.join("run-v0.9.0").exists() && !dist.join("api").exists(),
        "a run directory holding no record is removed with its parent"
    );
    assert!(
        !dist.join("run-local").exists(),
        "the no-git run id belongs to no release and is not kept"
    );
    assert!(
        !dist.join("runner").exists(),
        "a name that only starts like a run dir's parent is removed"
    );

    // With no record to keep, the directory itself goes, as it always did.
    let bare = tmp.path().join("bare");
    std::fs::create_dir_all(bare.join("sub")).unwrap();
    std::fs::write(bare.join("sub/file"), "x").unwrap();
    let config = Config {
        dist: bare.clone(),
        ..Default::default()
    };
    enforce_dist_state(&config, &opts, &log).unwrap();
    assert!(!bare.exists());
}

/// A `--split` run creates its shard directory before any stage runs, so a
/// run refused after that point leaves an empty `dist/<shard>/` behind. The
/// retry must not trip over it: population is files, not directories, and a
/// shard holding only its own `context.json` produced nothing either.
#[test]
fn an_empty_split_shard_directory_is_not_dist_population() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let dist = tmp.path().join("dist");
    std::fs::create_dir_all(dist.join("linux")).unwrap();
    std::fs::write(dist.join("config.yaml"), "x").unwrap();
    let config = Config {
        dist: dist.clone(),
        ..Default::default()
    };
    let log = StageLogger::new("test", Verbosity::Quiet);
    enforce_dist_state(&config, &base_release_opts(), &log).unwrap();

    std::fs::write(dist.join("linux").join("context.json"), "{}").unwrap();
    enforce_dist_state(&config, &base_release_opts(), &log).unwrap();
}

/// The bookkeeping exemptions are anchored to the depth the run writes them
/// at: a file that merely shares a bookkeeping name deeper in the tree is a
/// stage artifact, and the gate must refuse to build over it.
#[test]
fn a_bookkeeping_name_below_the_dist_root_is_still_population() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let dist = tmp.path().join("dist");
    std::fs::create_dir_all(dist.join("sub")).unwrap();
    std::fs::write(dist.join("config.yaml"), "x").unwrap();
    std::fs::write(dist.join("sub").join("config.yaml"), "x").unwrap();
    let config = Config {
        dist,
        ..Default::default()
    };
    let log = StageLogger::new("test", Verbosity::Quiet);
    let err = enforce_dist_state(&config, &base_release_opts(), &log)
        .unwrap_err()
        .to_string();
    assert!(err.contains("sub/config.yaml"), "{err}");
}

/// `context.json` is a shard's own bookkeeping, so it is excused directly
/// inside `dist/<shard>/` and nowhere else.
#[test]
fn a_context_json_below_a_shard_directory_is_population() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let dist = tmp.path().join("dist");
    std::fs::create_dir_all(dist.join("linux").join("deeper")).unwrap();
    std::fs::write(dist.join("linux").join("context.json"), "{}").unwrap();
    let config = Config {
        dist: dist.clone(),
        ..Default::default()
    };
    let log = StageLogger::new("test", Verbosity::Quiet);
    enforce_dist_state(&config, &base_release_opts(), &log)
        .expect("a shard's own context.json is not population");

    std::fs::write(dist.join("linux").join("deeper").join("context.json"), "{}").unwrap();
    let err = enforce_dist_state(&config, &base_release_opts(), &log)
        .unwrap_err()
        .to_string();
    assert!(err.contains("linux/deeper/context.json"), "{err}");
}

/// A shard directory holding an artifact IS population, and the gate names it
/// by its `dist`-relative path so the operator can find it.
#[test]
fn a_split_shard_holding_an_artifact_is_refused_by_its_relative_path() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let dist = tmp.path().join("dist");
    std::fs::create_dir_all(dist.join("linux")).unwrap();
    std::fs::write(dist.join("linux").join("context.json"), "{}").unwrap();
    std::fs::write(dist.join("linux").join("myapp_linux_amd64.tar.gz"), "x").unwrap();
    let config = Config {
        dist,
        ..Default::default()
    };
    let log = StageLogger::new("test", Verbosity::Quiet);
    let err = enforce_dist_state(&config, &base_release_opts(), &log)
        .unwrap_err()
        .to_string();
    assert!(err.contains("is not empty"), "{err}");
    assert!(err.contains("linux/myapp_linux_amd64.tar.gz"), "{err}");
}

/// Bookkeeping only the run that wrote it produces (a `matrix.json` from an
/// earlier `--split`) must not outlive the gate: once the population check
/// passes, every bookkeeping file present is removed.
#[test]
fn passing_the_dist_gate_removes_the_previous_run_bookkeeping() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let dist = tmp.path().join("dist");
    std::fs::create_dir_all(&dist).unwrap();
    for name in ["config.yaml", "matrix.json"] {
        std::fs::write(dist.join(name), "x").unwrap();
    }
    let config = Config {
        dist: dist.clone(),
        ..Default::default()
    };
    let log = StageLogger::new("test", Verbosity::Quiet);
    enforce_dist_state(&config, &base_release_opts(), &log).unwrap();
    assert!(
        !dist.join("matrix.json").exists(),
        "stale matrix.json survived"
    );
    assert!(
        !dist.join("config.yaml").exists(),
        "stale config.yaml survived"
    );
}

/// A refused gate deletes nothing — the operator still sees the dist that
/// tripped it.
#[test]
fn a_refused_dist_gate_leaves_the_bookkeeping_in_place() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let dist = tmp.path().join("dist");
    std::fs::create_dir_all(&dist).unwrap();
    std::fs::write(dist.join("matrix.json"), "x").unwrap();
    std::fs::write(dist.join("myapp_linux_amd64.tar.gz"), "x").unwrap();
    let config = Config {
        dist: dist.clone(),
        ..Default::default()
    };
    let log = StageLogger::new("test", Verbosity::Quiet);
    enforce_dist_state(&config, &base_release_opts(), &log).unwrap_err();
    assert!(
        dist.join("matrix.json").exists(),
        "a refused gate deleted bookkeeping"
    );
}

/// `--dry-run` announces the removal at status and touches nothing.
#[test]
fn dry_run_reports_stale_bookkeeping_without_removing_it() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let dist = tmp.path().join("dist");
    std::fs::create_dir_all(&dist).unwrap();
    std::fs::write(dist.join("matrix.json"), "x").unwrap();
    let config = Config {
        dist: dist.clone(),
        ..Default::default()
    };
    let (log, capture) = StageLogger::with_capture("test", Verbosity::Quiet);
    let opts = ReleaseOpts {
        dry_run: true,
        ..base_release_opts()
    };
    enforce_dist_state(&config, &opts, &log).unwrap();
    assert!(dist.join("matrix.json").exists(), "dry-run deleted a file");
    let lines = capture.all_messages();
    assert!(
        lines.contains(&(
            anodizer_core::log::LogLevel::Status,
            "(dry-run) would remove stale matrix.json".to_string(),
        )),
        "{lines:?}"
    );
}

/// One artifact next to the bookkeeping is population: the gate refuses and
/// names the entry it tripped over, never the bookkeeping file.
#[test]
fn dist_holding_bookkeeping_and_an_artifact_is_refused() {
    let tmp = tempfile::tempdir().expect("create tempdir");
    let dist = tmp.path().join("dist");
    std::fs::create_dir_all(&dist).unwrap();
    std::fs::write(dist.join("config.yaml"), "x").unwrap();
    std::fs::write(dist.join("myapp_linux_amd64.tar.gz"), "x").unwrap();
    let config = Config {
        dist,
        ..Default::default()
    };
    let log = StageLogger::new("test", Verbosity::Quiet);
    let err = enforce_dist_state(&config, &base_release_opts(), &log)
        .unwrap_err()
        .to_string();
    assert!(err.contains("is not empty"), "{err}");
    assert!(err.contains("myapp_linux_amd64.tar.gz"), "{err}");
    assert!(!err.contains("config.yaml"), "{err}");
}

// A repository git refuses to read is not "no release tags at HEAD"

fn refused_repository() -> anyhow::Error {
    anyhow::Error::new(anodizer_core::git::RepositoryUnreadable {
        message: "detected dubious ownership in repository at '/src'".to_string(),
    })
    .context("failed to read tags at HEAD")
}

/// The whole tagless-mode population, asked both questions: a mode that never
/// consults HEAD's tags tolerates a repository git cannot read, and one that
/// does consult them never does. The two answers come from one list, so the
/// scan is what proves a new mode joined it.
#[test]
fn every_tagless_mode_answers_both_questions_the_same_way() {
    type ModeSetter = fn(&mut ReleaseOpts);
    let modes: [(&str, ModeSetter); 7] = [
        ("--snapshot", |o| o.snapshot = true),
        ("--nightly", |o| o.nightly = true),
        ("--dry-run", |o| o.dry_run = true),
        ("--publish-only", |o| o.publish_only = true),
        ("--announce-only", |o| o.announce_only = true),
        ("--split", |o| o.split = true),
        ("--merge", |o| o.merge = true),
    ];
    for (flag, set) in modes {
        let mut opts = base_release_opts();
        set(&mut opts);
        assert!(
            !super::run::selection_depends_on_head_tags(&opts),
            "{flag} does not read HEAD's tags to pick crates"
        );
        let log = StageLogger::new("release", Verbosity::Quiet);
        super::run::recover_crate_selection(Err(refused_repository()), &opts, &log)
            .unwrap_or_else(|e| panic!("{flag} must survive an unreadable repository: {e:#}"));
    }
    let plain = base_release_opts();
    assert!(
        super::run::selection_depends_on_head_tags(&plain),
        "a plain release picks its crates from HEAD's tags"
    );
    let log = StageLogger::new("release", Verbosity::Quiet);
    super::run::recover_crate_selection(Err(refused_repository()), &plain, &log)
        .expect_err("a plain release fails on an unreadable repository");
}

#[test]
fn release_fails_when_git_refuses_the_repository() {
    let opts = base_release_opts();
    let (log, capture) = StageLogger::with_capture("release", Verbosity::Normal);
    let err = super::run::recover_crate_selection(Err(refused_repository()), &opts, &log)
        .expect_err("a repository git cannot read must fail the release");
    let text = format!("{err:#}");
    assert!(
        text.contains("dubious ownership"),
        "git's own error must reach the operator: {text}"
    );
    assert_eq!(
        capture.warn_count(),
        0,
        "the run fails; it does not warn and carry on"
    );
}

#[test]
fn a_crate_selection_release_does_not_recover_from_an_unreadable_repository() {
    // `--crate foo` names the crate itself, so HEAD's tags do not pick the
    // selection — but the run still tags, builds and publishes out of a
    // repository git must be able to read.
    let mut opts = base_release_opts();
    opts.crate_names = vec!["myapp".to_string()];
    let (log, capture) = StageLogger::with_capture("release", Verbosity::Normal);
    let err = super::run::recover_crate_selection(Err(refused_repository()), &opts, &log)
        .expect_err("a named crate does not make an unreadable repository survivable");
    assert!(
        format!("{err:#}").contains("dubious ownership"),
        "git's own error must reach the operator: {err:#}"
    );
    assert_eq!(
        capture.warn_count(),
        0,
        "the run fails; it does not warn and carry on"
    );
}

#[test]
fn an_all_crates_release_does_not_recover_from_an_unreadable_repository() {
    let mut opts = base_release_opts();
    opts.all = true;
    let (log, capture) = StageLogger::with_capture("release", Verbosity::Normal);
    super::run::recover_crate_selection(Err(refused_repository()), &opts, &log)
        .expect_err("--all does not make an unreadable repository survivable");
    assert_eq!(capture.warn_count(), 0, "the run fails; it does not warn");
}

#[test]
fn snapshot_release_warns_when_git_refuses_the_repository() {
    let mut opts = base_release_opts();
    opts.snapshot = true;
    let (log, capture) = StageLogger::with_capture("release", Verbosity::Normal);
    let selected = super::run::recover_crate_selection(Err(refused_repository()), &opts, &log)
        .expect("a snapshot never consults HEAD's tags, so it continues");
    assert!(selected.is_empty(), "got {selected:?}");
    let warnings: Vec<String> = capture
        .all_messages()
        .into_iter()
        .filter(|(lvl, _)| *lvl == anodizer_core::log::LogLevel::Warn)
        .map(|(_, m)| m)
        .collect();
    assert_eq!(warnings.len(), 1, "exactly one warning; got {warnings:?}");
    assert!(
        warnings[0].contains("dubious ownership"),
        "the warning must carry git's own error: {warnings:?}"
    );
}

/// The preflight page quotes the whole abort as the operator sees it: the
/// report's own summary and bullets, then the line the release gate bails
/// with. Each is produced here from the real code and the page's lines have to
/// match exactly, in page order.
#[test]
fn the_abort_quoted_in_the_preflight_docs_is_what_a_failed_preflight_produces() {
    use anodizer_core::env_preflight::{
        EnvProbes, EnvRequirement, KeyKind, SourcedRequirement, evaluate,
    };
    use std::collections::HashMap;

    let page = anodizer_core::test_helpers::docs_pages::read_docs_page("general/preflight.md");
    let quoted: Vec<String> = page
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("Error "))
        .map(str::to_string)
        .collect();

    let sourced = |source: &str, requirement: EnvRequirement| {
        SourcedRequirement::new(source.to_string(), requirement)
    };
    let mut requirements = vec![
        sourced(
            "stage:sign",
            EnvRequirement::Tool {
                name: "cosign".to_string(),
            },
        ),
        sourced(
            "stage:docker-sign",
            EnvRequirement::Tool {
                name: "cosign".to_string(),
            },
        ),
        sourced(
            "stage:sign",
            EnvRequirement::EnvAllOf {
                vars: vec!["COSIGN_KEY".to_string()],
            },
        ),
        sourced(
            "stage:docker-sign",
            EnvRequirement::EnvAllOf {
                vars: vec!["COSIGN_KEY".to_string()],
            },
        ),
        sourced(
            "publish:aur",
            EnvRequirement::KeyEnv {
                kind: KeyKind::SshPrivate,
                var: "AUR_SSH_KEY".to_string(),
            },
        ),
        sourced(
            "stage:blob",
            EnvRequirement::Endpoint {
                url: "http://minio.svc:9003".to_string(),
            },
        ),
    ];
    // Twenty satisfied tool checks, so the summary counts the twenty-four a
    // configured release evaluates rather than only the failing four.
    for n in 0..20 {
        requirements.push(sourced(
            "stage:build",
            EnvRequirement::Tool {
                name: format!("tool-{n}"),
            },
        ));
    }

    let env: HashMap<&str, &str> = HashMap::from([(
        "AUR_SSH_KEY",
        "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEA\n",
    )]);
    let report = evaluate(
        &requirements,
        &|var| env.get(var).map(|v| (*v).to_string()),
        &EnvProbes {
            tool: &|name| name != "cosign",
            endpoint: &|_| Err("connection refused".to_string()),
            docker: &|| true,
        },
    );

    let mut produced: Vec<String> = report
        .to_string()
        .trim_end_matches('\n')
        .lines()
        .map(str::to_string)
        .collect();
    produced.push(crate::commands::preflight::preflight_failure_message(
        &report,
    ));
    // The shallow-checkout refusal is quoted further down the page.
    produced.push(crate::commands::preflight::shallow_checkout_refusal());

    assert_eq!(quoted, produced, "the page's Error lines");
    assert_eq!(quoted.len(), 7, "the errors the page quotes");
}

/// Read every `Error ` line a docs page quotes, in page order, with the label
/// and the renderer's indentation stripped. A line carrying the elision
/// character is an abbreviation of real output rather than a claim about it,
/// so it is left out.
fn quoted_error_lines(relative: &str) -> Vec<String> {
    anodizer_core::test_helpers::docs_pages::read_docs_page(relative)
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("Error "))
        .filter(|line| !line.contains('\u{2026}'))
        .map(str::to_string)
        .collect()
}

/// The release-resilience page opens by quoting the exit a failed required
/// publisher produces, so a reword of the gate or of the sentence the release
/// wrapper passes it leaves the page showing a line the binary no longer
/// prints.
///
/// The page's other errors come from four more producers and are tested where
/// each of them lives; the error count is asserted in every one of those
/// tests, so a newly quoted line fails until it is tested somewhere.
#[test]
fn the_required_failure_exit_quoted_in_the_resilience_docs_is_what_the_gate_produces() {
    use anodizer_core::publish_report::PublisherOutcome;

    let ctx = ctx_with_report(
        "homebrew",
        true,
        PublisherOutcome::Failed("git push refused".into()),
        ContextOptions::default(),
    );
    let err = gate_required_failures(&ctx).expect_err("a failed required publisher exits nonzero");

    let quoted = quoted_error_lines("advanced/release-resilience.md");
    assert_eq!(quoted[0], format!("{err:#}"), "the page's first Error line");
    assert_eq!(quoted.len(), 7, "the errors the page quotes");
}

/// cfgd's release shape: two tag families sharing one GitHub repository,
/// the main track `make_latest: auto` and the operator `make_latest: false`,
/// both `mode: keep-existing`, `prerelease: auto`, `draft: false`.
const SHARED_REPOSITORY_TRACKS: &str = r#"
project_name: cfgd
workspaces:
  - name: cfgd
    crates:
      - name: cfgd
        path: .
        tag_template: "v{{ Version }}"
        release:
          github: { owner: o, name: r }
          draft: false
          prerelease: auto
          make_latest: auto
          mode: keep-existing
          replace_existing_draft: true
          replace_existing_artifacts: true
  - name: cfgd-operator
    crates:
      - name: cfgd-operator
        path: .
        tag_template: "operator-v{{ Version }}"
        release:
          github: { owner: o, name: r }
          draft: false
          prerelease: auto
          make_latest: false
          mode: keep-existing
          replace_existing_draft: true
          replace_existing_artifacts: true
"#;

/// A repository holding `tags` (beside the fixture's `v0.1.0`) whose
/// `origin` is `https://github.com/o/r.git`.
fn shared_repository_checkout(tags: &[&str]) -> tempfile::TempDir {
    let repo = tempfile::tempdir().expect("tempdir");
    anodizer_core::test_helpers::init_git_repo_with_commits(repo.path(), &["initial"]);
    for t in tags {
        anodizer_core::test_helpers::git_test_ok(repo.path(), &["tag", t]);
    }
    anodizer_core::test_helpers::git_test_ok(
        repo.path(),
        &["remote", "add", "origin", "https://github.com/o/r.git"],
    );
    // The origin names a real forge so the repository is detected from it.
    // A proxy at the refusing address keeps the run's tag listing of it off
    // the network: `protocol.https.allow` would not, since the network
    // guard's GIT_ALLOW_PROTOCOL takes precedence over it, and git's
    // `http.proxy` takes precedence over the guard's proxy variables.
    anodizer_core::test_helpers::git_test_ok(
        repo.path(),
        &["config", "http.proxy", "http://127.0.0.1:1"],
    );
    repo
}

/// Run the release stage the way `release --publish-only --crate <name>`
/// does for a new release (the workspace overlay, then the stage) against a
/// responder that records every GitHub request, and return the method,
/// path and body of each request sent to the repository's release routes.
/// The checkout holds `tags`.
fn release_requests_for_track(
    crate_name: &str,
    tag: &str,
    tags: &[&str],
) -> Vec<(String, String, String)> {
    let repo = shared_repository_checkout(tags);
    let config: Config =
        serde_yaml_ng::from_str(SHARED_REPOSITORY_TRACKS).expect("cfgd-shaped config");
    release_requests_for_config(config, crate_name, tag, repo.path(), false)
}

/// [`release_requests_for_track`] over `config`, in the checkout `repo`. With
/// `detect`, the run fills the release blocks from the checkout's `origin`
/// after the overlay, in the order `release` runs them.
fn release_requests_for_config(
    config: Config,
    crate_name: &str,
    tag: &str,
    repo: &std::path::Path,
    detect: bool,
) -> Vec<(String, String, String)> {
    release_requests_in_mode(config, crate_name, tag, repo, detect, false)
}

/// [`release_requests_for_config`], as a `--publish-only` run when
/// `publish_only` is set.
fn release_requests_in_mode(
    mut config: Config,
    crate_name: &str,
    tag: &str,
    repo: &std::path::Path,
    detect: bool,
    publish_only: bool,
) -> Vec<(String, String, String)> {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use anodizer_core::config::{GitHubUrlsConfig, HumanDuration, RetryConfig};
    use anodizer_core::stage::Stage;
    use anodizer_core::test_helpers::TestContextBuilder;
    use anodizer_core::test_helpers::scripted_responder::{
        ScriptedRoute, spawn_scripted_responder_with,
    };

    fn ok(status: &str, body: String) -> &'static str {
        Box::leak(
            format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_boxed_str(),
        )
    }
    let tag_owned = tag.to_string();
    let (addr, requests) = spawn_scripted_responder_with(move |addr| {
        let release = |draft: bool| {
            serde_json::json!({
                "id": 42,
                "node_id": "RL_42",
                "tag_name": tag_owned,
                "target_commitish": "main",
                "name": tag_owned,
                "draft": draft,
                "prerelease": false,
                "created_at": "2026-10-15T14:20:49Z",
                "published_at": null,
                "author": null,
                "assets": [],
                "tarball_url": null,
                "zipball_url": null,
                "body": null,
                "url": format!("http://{addr}/repos/o/r/releases/42"),
                "html_url": format!("http://{addr}/o/r/releases/42"),
                "assets_url": format!("http://{addr}/repos/o/r/releases/42/assets"),
                "upload_url": format!("http://{addr}/upload/42{{?name,label}}"),
            })
            .to_string()
        };
        vec![
            ScriptedRoute {
                method: "GET",
                path_pattern: "/repos/o/r/releases?per_page=100&page=1",
                response: ok("200 OK", "[]".to_string()),
                times: None,
            },
            ScriptedRoute {
                method: "POST",
                path_pattern: "/repos/o/r/releases",
                response: ok("201 Created", release(true)),
                times: Some(1),
            },
            ScriptedRoute {
                method: "GET",
                path_pattern: "/repos/o/r/releases/42",
                response: ok("200 OK", release(true)),
                times: None,
            },
            ScriptedRoute {
                method: "PATCH",
                path_pattern: "/repos/o/r/releases/42",
                response: ok("200 OK", release(false)),
                times: None,
            },
        ]
    });
    let base = format!("http://{addr}");

    let log = StageLogger::new("test", anodizer_core::log::Verbosity::Quiet);
    crate::commands::helpers::apply_workspace_scope(
        &mut config,
        None,
        &[crate_name.to_string()],
        &log,
    )
    .expect("overlay the track's workspace");
    if detect {
        let _cwd = anodizer_core::test_helpers::CwdGuard::new(repo).expect("enter the checkout");
        crate::commands::helpers::auto_detect_github(
            &mut config,
            &log,
            false,
            std::path::Path::new("."),
        )
        .expect("fill the release blocks from origin");
    }

    let tmp = tempfile::tempdir().unwrap();
    let mut ctx = TestContextBuilder::new()
        .tag(tag)
        .token(Some("test-token".to_string()))
        .env("ANODIZER_GITHUB_API_BASE", &base)
        .dist(tmp.path().join("dist"))
        .build();
    let dist = ctx.config.dist.clone();
    ctx.config = config;
    ctx.config.dist = dist;
    ctx.options.selected_crates = vec![crate_name.to_string()];
    ctx.options.publish_only = publish_only;
    ctx.options.project_root = Some(repo.to_path_buf());
    ctx.config.github_urls = Some(GitHubUrlsConfig {
        api: Some(base.clone()),
        upload: Some(base.clone()),
        download: Some(base),
        skip_tls_verify: None,
    });
    ctx.config.retry = Some(RetryConfig {
        attempts: 1,
        delay: HumanDuration(std::time::Duration::from_millis(1)),
        max_delay: HumanDuration(std::time::Duration::from_millis(1)),
        max_elapsed: None,
    });

    anodizer_stage_release::ReleaseStage
        .run(&mut ctx)
        .expect("the release stage creates and publishes the release");

    requests
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.path.starts_with("/repos/o/r/releases"))
        .map(|r| (r.method.clone(), r.path.clone(), r.body.clone()))
        .collect()
}

/// The make_latest value each request to the release routes carried, for
/// the requests that write a release (POST and PATCH).
fn make_latest_sent(requests: &[(String, String, String)]) -> Vec<(String, Option<String>)> {
    requests
        .iter()
        .filter(|(method, _, _)| method == "POST" || method == "PATCH")
        .map(|(method, _, body)| {
            let json: serde_json::Value = serde_json::from_str(body).expect("JSON body");
            (
                method.clone(),
                json.get("make_latest")
                    .and_then(|v| v.as_str())
                    .map(str::to_string),
            )
        })
        .collect()
}

/// operator-v0.11.0 became `releases/latest` on cfgd although its block
/// sets `make_latest: false`. The operator's per-crate run reads its own
/// block after the workspace overlay and sends `"false"` on the draft
/// create and on the publish PATCH; no request after it drops the value.
#[test]
fn a_track_with_make_latest_false_sends_false_on_every_release_write() {
    let requests = release_requests_for_track("cfgd-operator", "operator-v0.11.0", &[]);
    assert_eq!(
        make_latest_sent(&requests),
        [
            ("POST".to_string(), Some("false".to_string())),
            ("PATCH".to_string(), Some("false".to_string())),
        ],
        "{requests:#?}"
    );
}

/// The main track's `make_latest: auto`, in a repository that also holds
/// another tag family, claims latest explicitly (`"true"`). Sent as
/// `"legacy"`, GitHub picked latest by creation date, which handed it to
/// whichever track was cut from the newest commit: the operator.
#[test]
fn an_auto_track_sharing_its_repository_sends_true_for_a_stable_tag() {
    let requests = release_requests_for_track("cfgd", "v0.12.0", &["v0.11.0", "operator-v0.20.0"]);
    assert_eq!(
        make_latest_sent(&requests),
        [
            ("POST".to_string(), None),
            ("PATCH".to_string(), Some("true".to_string())),
        ],
        "{requests:#?}"
    );
}

/// A hotfix cut on an older line after a newer stable release of the same
/// family, and a re-publish of an older tag, keep latest where it is: `auto`
/// on a shared repository sends `"false"` on the create and the publish.
#[test]
fn an_auto_track_sharing_its_repository_sends_false_for_a_hotfix_and_a_republish() {
    for (tags, tag) in [
        (&["v0.12.0"][..], "v0.11.5"),
        (&["v0.12.0", "v0.13.0"][..], "v0.12.0"),
    ] {
        let requests = release_requests_for_track("cfgd", tag, tags);
        assert_eq!(
            make_latest_sent(&requests),
            [
                ("POST".to_string(), Some("false".to_string())),
                ("PATCH".to_string(), Some("false".to_string())),
            ],
            "{tag} with {tags:?}: {requests:#?}"
        );
    }
}

/// A lockstep workspace releases one version under two tag families into
/// one repository, so latest belongs to the release owner's family (`v`,
/// the first crate with a `release:` block): its release resolves as on any
/// shared repository, and the other family's release is sent `false` on the
/// create and the publish under `auto` and unset alike, while an explicit
/// value is sent as written. A family whose crate writes its own version is
/// not held off.
#[test]
fn a_lockstep_workspace_gives_latest_to_the_owners_family_only() {
    let config = |make_latest: &str, inherit_tools: bool| -> (Config, tempfile::TempDir) {
        let repo = shared_repository_checkout(&["tools-v0.1.0"]);
        std::fs::write(
            repo.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"core\", \"tools\"]\n[workspace.package]\nversion = \"0.2.0\"\n",
        )
        .unwrap();
        for (name, version) in [
            ("core", "version.workspace = true"),
            (
                "tools",
                if inherit_tools {
                    "version.workspace = true"
                } else {
                    "version = \"0.2.0\""
                },
            ),
        ] {
            std::fs::create_dir_all(repo.path().join(name)).unwrap();
            anodizer_core::test_helpers::cargo_fixture::write_manifest(
                &repo.path().join(name).join("Cargo.toml"),
                &format!("[package]\nname = \"{name}\"\n{version}\n"),
            );
        }
        let yaml = format!(
            "project_name: proj\ncrates:\n  - name: core\n    path: core\n    tag_template: \"v{{{{ Version }}}}\"\n    release:\n      github: {{ owner: o, name: r }}\n      draft: false\n      make_latest: auto\n  - name: tools\n    path: tools\n    tag_template: \"tools-v{{{{ Version }}}}\"\n    release:\n      github: {{ owner: o, name: r }}\n      draft: false\n{make_latest}"
        );
        (
            serde_yaml_ng::from_str(&yaml).expect("lockstep config"),
            repo,
        )
    };
    let sent = |crate_name: &str, tag: &str, make_latest: &str, inherit_tools: bool| {
        let (config, repo) = config(make_latest, inherit_tools);
        anodizer_core::test_helpers::git_test_ok(repo.path(), &["tag", tag]);
        let requests = release_requests_for_config(config, crate_name, tag, repo.path(), false);
        make_latest_sent(&requests)
    };
    let both = |v: Option<&str>| {
        [
            ("POST".to_string(), v.map(str::to_string)),
            ("PATCH".to_string(), v.map(str::to_string)),
        ]
    };
    let owner = [
        ("POST".to_string(), None),
        ("PATCH".to_string(), Some("true".to_string())),
    ];
    assert_eq!(
        sent("core", "v0.2.0", "", true),
        owner,
        "the owner's family"
    );
    assert_eq!(
        sent("tools", "tools-v0.2.0", "      make_latest: auto\n", true),
        both(Some("false")),
        "the other family under auto"
    );
    assert_eq!(
        sent("tools", "tools-v0.2.0", "", true),
        both(Some("false")),
        "the other family with make_latest unset"
    );
    assert_eq!(
        sent("tools", "tools-v0.2.0", "      make_latest: true\n", true),
        [
            ("POST".to_string(), None),
            ("PATCH".to_string(), Some("true".to_string())),
        ],
        "an explicit true is sent as written"
    );
    assert_eq!(
        sent("tools", "tools-v0.2.0", "      make_latest: auto\n", false),
        owner,
        "a crate writing its own version tops its own family"
    );
}

/// The family that holds latest in a lockstep workspace is the first crate,
/// in repository order, that takes the shared version and whose release this
/// run makes. In a top-level `crates:` list and in one `workspaces:` group,
/// run as `--crate tools` and as `--publish-only --crate tools`: with the
/// owner's release on, `tools` is sent `false` on the create and the publish
/// (a template rendering `auto` included, which follows the auto rule); with
/// the owner's `release.skip: true`, `tools` takes latest (`true` on the
/// publish), and so does the template rendering `auto`. The owner's own
/// release under that template resolves as on any shared repository.
#[test]
fn a_lockstep_owner_whose_release_is_skipped_hands_latest_to_the_next_family() {
    let block = |name: &str, family: &str, release: &str, indent: &str| {
        format!(
            "{indent}- name: {name}\n{indent}  path: {name}\n{indent}  tag_template: \"{family}{{{{ Version }}}}\"\n{indent}  release:\n{indent}    github: {{ owner: o, name: r }}\n{indent}    draft: false\n{release}"
        )
    };
    type Shape<'a> = &'a dyn Fn(String, String) -> String;
    let top_level =
        |core: String, tools: String| format!("project_name: proj\ncrates:\n{core}{tools}");
    let one_group = |core: String, tools: String| {
        format!("project_name: proj\nworkspaces:\n  - name: all\n    crates:\n{core}{tools}")
    };
    let shapes: [(&str, Shape); 2] = [
        ("top-level crates", &top_level),
        ("workspaces group", &one_group),
    ];
    let sent = |shape: Shape,
                indent: &str,
                core_release: &str,
                tools_release: &str,
                crate_name: &str,
                tag: &str,
                publish_only: bool| {
        let repo = shared_repository_checkout(&["tools-v0.1.0"]);
        std::fs::write(
            repo.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"core\", \"tools\"]\n[workspace.package]\nversion = \"0.2.0\"\n",
        )
        .unwrap();
        for name in ["core", "tools"] {
            std::fs::create_dir_all(repo.path().join(name)).unwrap();
            anodizer_core::test_helpers::cargo_fixture::write_manifest(
                &repo.path().join(name).join("Cargo.toml"),
                &format!("[package]\nname = \"{name}\"\nversion.workspace = true\n"),
            );
        }
        let pad = |field: &str| {
            field
                .lines()
                .map(|l| format!("{indent}    {l}\n"))
                .collect::<String>()
        };
        let yaml = shape(
            block("core", "v", &pad(core_release), indent),
            block("tools", "tools-v", &pad(tools_release), indent),
        );
        let config: Config = serde_yaml_ng::from_str(&yaml).expect("lockstep config");
        anodizer_core::test_helpers::git_test_ok(repo.path(), &["tag", tag]);
        make_latest_sent(&release_requests_in_mode(
            config,
            crate_name,
            tag,
            repo.path(),
            false,
            publish_only,
        ))
    };
    let held_off = [
        ("POST".to_string(), Some("false".to_string())),
        ("PATCH".to_string(), Some("false".to_string())),
    ];
    let latest = [
        ("POST".to_string(), None),
        ("PATCH".to_string(), Some("true".to_string())),
    ];
    let template = "make_latest: '{{ \"auto\" }}'";
    for (name, shape) in shapes {
        let indent = if name == "workspaces group" {
            "      "
        } else {
            "  "
        };
        for publish_only in [false, true] {
            let mode = if publish_only {
                "--publish-only --crate tools"
            } else {
                "--crate tools"
            };
            for tools in ["make_latest: auto", template] {
                assert_eq!(
                    sent(
                        shape,
                        indent,
                        "make_latest: auto",
                        tools,
                        "tools",
                        "tools-v0.2.0",
                        publish_only
                    ),
                    held_off,
                    "{name}, {mode}, {tools}: the owner releases, so tools is held off"
                );
                assert_eq!(
                    sent(
                        shape,
                        indent,
                        "skip: true",
                        tools,
                        "tools",
                        "tools-v0.2.0",
                        publish_only
                    ),
                    latest,
                    "{name}, {mode}, {tools}: the owner skips its release, so tools takes latest"
                );
            }
        }
        assert_eq!(
            sent(
                shape,
                indent,
                template,
                "make_latest: auto",
                "core",
                "v0.2.0",
                false
            ),
            latest,
            "{name}: a template rendering auto on the owner resolves as auto"
        );
    }

    // The owner in a workspace of its own whose `skip:` turns its release
    // off: a run scoped to the other workspace (`--crate tools` overlays
    // `wtools`) reads `wcore`'s list from the repository's record, so latest
    // goes where `check config` says it goes.
    let indent = "      ";
    for core_skip in ["[release]", "[github-release]", "[announce]", "[]"] {
        let two_groups = |core: String, tools: String| {
            format!(
                "project_name: proj\nworkspaces:\n  - name: wcore\n    skip: {core_skip}\n    crates:\n{core}  - name: wtools\n    crates:\n{tools}"
            )
        };
        let expected = if core_skip.contains("release") {
            &latest
        } else {
            &held_off
        };
        for publish_only in [false, true] {
            for tools in ["make_latest: auto", template] {
                assert_eq!(
                    &sent(
                        &two_groups,
                        indent,
                        "make_latest: auto",
                        tools,
                        "tools",
                        "tools-v0.2.0",
                        publish_only
                    ),
                    expected,
                    "two workspaces, wcore skip: {core_skip}, publish_only {publish_only}, {tools}"
                );
            }
        }
    }
}

/// A track that leaves `github:` to the `origin` remote shares the
/// repository with a track that names it, under `--crate`: the overlay
/// records the repository's crates before the remote fills the blocks, and
/// the record must carry the detected repository so `auto` is still read on
/// a shared repository (`"true"` for a stable tag, not `legacy`).
#[test]
#[serial_test::serial(cwd)]
fn a_track_whose_repository_comes_from_origin_is_seen_sharing_it_under_crate() {
    let mut config: Config =
        serde_yaml_ng::from_str(SHARED_REPOSITORY_TRACKS).expect("cfgd-shaped config");
    for ws in config.workspaces.iter_mut().flatten() {
        for krate in &mut ws.crates {
            if krate.name == "cfgd"
                && let Some(release) = krate.release.as_mut()
            {
                release.github = None;
            }
        }
    }
    let repo = shared_repository_checkout(&["v0.11.0"]);
    let requests = release_requests_for_config(config, "cfgd", "v0.12.0", repo.path(), true);
    assert_eq!(
        make_latest_sent(&requests),
        [
            ("POST".to_string(), None),
            ("PATCH".to_string(), Some("true".to_string())),
        ],
        "{requests:#?}"
    );
}

/// Change detection starts each crate's range at its family's latest tag,
/// read by the whole template: with the release tag at HEAD no crate has
/// changed in any config mode, though both changed since the rc before it.
#[test]
#[serial_test::serial(cwd)]
fn change_detection_starts_a_suffixed_family_at_its_release_not_its_rc_in_every_mode() {
    use anodizer_core::test_helpers::tag_families::{
        ModeFixture, suffixed_family_configs, suffixed_family_repo,
    };
    let repo = suffixed_family_repo();
    let _cwd = anodizer_core::test_helpers::CwdGuard::new(repo.path()).unwrap();
    let log = StageLogger::new("test", Verbosity::Quiet);
    for ModeFixture { mode, config, .. } in suffixed_family_configs() {
        let changed = detect_changed_crates(repo.path(), &config.crates, None, None, None, &log)
            .unwrap_or_else(|e| panic!("{mode}: {e:#}"));
        assert!(changed.is_empty(), "{mode}: {changed:?}");
    }
}

/// `--prepare` skips the publish stage, so after the stages the run neither
/// runs a custom publisher nor closes a milestone (both write to an external
/// system), and its preflight does not announce a close. The same config
/// without the skip reaches both, which holds that the gate (not an empty
/// config) is what keeps them quiet.
#[test]
fn prepare_runs_no_custom_publisher_and_closes_no_milestone_in_every_config_mode() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use anodizer_core::artifact::{Artifact, ArtifactKind};
    use anodizer_core::config::{
        GitLabUrlsConfig, MilestoneConfig, PublisherConfig, ReleaseConfig, ScmRepoConfig,
    };
    use anodizer_core::test_helpers::scripted_responder::spawn_scripted_responder;
    use anodizer_core::test_helpers::tag_families::{
        SCOPE_MODES, scope_mode_config, two_family_repo,
    };

    let repo = two_family_repo();
    for mode in SCOPE_MODES {
        for prepare in [true, false] {
            for with_publisher in [true, false] {
                let (addr, requests) = spawn_scripted_responder(Vec::new());
                let dist = tempfile::tempdir().expect("tempdir");
                let mut config = scope_mode_config(mode, |c| {
                    c.release = Some(ReleaseConfig {
                        gitlab: Some(ScmRepoConfig {
                            owner: "org".into(),
                            name: "repo".into(),
                            token: None,
                        }),
                        ..Default::default()
                    });
                });
                config.dist = dist.path().to_path_buf();
                config.gitlab_urls = Some(GitLabUrlsConfig {
                    api: Some(format!("http://{addr}")),
                    ..Default::default()
                });
                config.milestones = Some(vec![MilestoneConfig {
                    close: Some(true),
                    name_template: Some("{{ Tag }}".into()),
                    ..Default::default()
                }]);
                if with_publisher {
                    config.publishers = Some(vec![PublisherConfig {
                        name: Some("mirror".into()),
                        cmd: "anodizer-test-no-such-program".into(),
                        ..Default::default()
                    }]);
                }
                let mut options = ContextOptions {
                    token: Some("glpat-test".into()),
                    project_root: Some(repo.path().to_path_buf()),
                    ..Default::default()
                };
                if prepare {
                    context_setup::apply_prepare_mode_to_skip(&mut options.skip_stages);
                }
                let mut ctx = Context::new(config.clone(), options);
                ctx.token_type = anodizer_core::scm::ScmTokenType::GitLab;
                ctx.template_vars_mut().set("Tag", "v1.0.0");
                let archive = dist.path().join("app.tar.gz");
                std::fs::write(&archive, b"x").expect("write archive");
                ctx.artifacts.add(Artifact {
                    kind: ArtifactKind::Archive,
                    name: "app.tar.gz".into(),
                    path: archive,
                    target: Some("x86_64-unknown-linux-gnu".into()),
                    crate_name: "app".into(),
                    metadata: Default::default(),
                    size: None,
                });
                let (log, capture) = anodizer_core::log::StageLogger::with_capture(
                    "test",
                    anodizer_core::log::Verbosity::Quiet,
                );
                let milestones = config.milestones.clone().expect("milestones");
                milestones::preflight_milestones(&milestones, &mut ctx, &log)
                    .unwrap_or_else(|e| panic!("mode {mode}: milestone preflight: {e:#}"));
                let result = run_post_pipeline(&mut ctx, &config, false, &log);
                let messages: Vec<String> =
                    capture.all_messages().into_iter().map(|(_, m)| m).collect();
                let sent = requests.lock().expect("request log").len();
                let case = format!("mode {mode}, prepare {prepare}, publisher {with_publisher}");
                assert_eq!(
                    messages
                        .iter()
                        .any(|m| m == "will close milestone 'v1.0.0' on org/repo"),
                    !prepare,
                    "{case}: the preflight names a close only when the run closes: {messages:?}"
                );
                if prepare {
                    result.unwrap_or_else(|e| panic!("{case}: {e:#}"));
                    assert_eq!(sent, 0, "{case}: no request may reach the forge");
                    let quoted = milestone_close_lines_quoted_in_the_docs();
                    assert_eq!(quoted.len(), 1, "milestones.md quotes one line: {quoted:?}");
                    assert!(
                        messages.contains(&quoted[0]),
                        "{case}: {quoted:?} in {messages:?}"
                    );
                    assert!(
                        messages
                            .iter()
                            .any(|m| m == "skipped milestone close — implied by --skip=publish"),
                        "{case}: {messages:?}"
                    );
                    assert_eq!(
                        messages
                            .iter()
                            .any(|m| m == "skipped custom publishers — implied by --skip=publish"),
                        with_publisher,
                        "{case}: {messages:?}"
                    );
                } else if with_publisher {
                    let err = result.expect_err("the missing publisher program must fail");
                    assert!(format!("{err:#}").contains("mirror"), "{case}: {err:#}");
                } else {
                    result.unwrap_or_else(|e| panic!("{case}: {e:#}"));
                    assert!(sent > 0, "{case}: the milestone close must reach the forge");
                }
            }
        }
    }
}

/// The lines of the ```text blocks under milestones.md's "When the close
/// runs", the page's only fenced output.
fn milestone_close_lines_quoted_in_the_docs() -> Vec<String> {
    use anodizer_core::test_helpers::docs_pages::{fenced_blocks, read_docs_page};
    let page = read_docs_page("publish/milestones.md");
    let section: Vec<&str> = page
        .lines()
        .skip_while(|line| *line != "## When the close runs")
        .skip(1)
        .take_while(|line| !line.starts_with("## "))
        .collect();
    let text_blocks: Vec<String> = fenced_blocks(&page)
        .into_iter()
        .filter(|block| block.info == "text")
        .map(|block| block.body.clone())
        .collect();
    let in_section: Vec<String> = fenced_blocks(&section.join("\n"))
        .into_iter()
        .filter(|block| block.info == "text")
        .flat_map(|block| block.body.lines().map(str::to_string).collect::<Vec<_>>())
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert_eq!(
        text_blocks.len(),
        1,
        "milestones.md holds one ```text block, under \"When the close runs\""
    );
    in_section
}

/// A run with no `--workspace` puts a `skip:` entry every workspace lists
/// into the run's `--skip`, and names each other entry it cannot apply to
/// its workspace's crates alone: a stage that acts on every crate at once,
/// and, when the crates share one tag, the announce stage and a publisher
/// that runs once for the repository (`npm`). The release stage and a
/// publisher whose work is one object per crate (`cargo`) read each crate's
/// workspace in every mode, so `release` and `cargo` are never named.
#[test]
fn a_workspace_skip_is_applied_or_named_in_every_config_mode() {
    use anodizer_core::test_helpers::tag_families::{SCOPE_MODES, scope_mode_config};
    for mode in SCOPE_MODES {
        let mut config = scope_mode_config(mode, |_| {});
        let crates = std::mem::take(&mut config.crates);
        config.workspaces = Some(
            crates
                .into_iter()
                .map(|c| WorkspaceConfig {
                    name: format!("ws-{}", c.name),
                    skip: if c.name == "app" && mode != "single" {
                        vec![]
                    } else {
                        ["announce", "sign", "release", "cargo", "npm"]
                            .map(String::from)
                            .to_vec()
                    },
                    crates: vec![c],
                    ..Default::default()
                })
                .collect(),
        );
        let (log, capture) = StageLogger::with_capture("release", Verbosity::Normal);
        crate::commands::helpers::warn_workspace_skips_not_applied_per_crate(
            &config,
            "release",
            |_| true,
            &log,
        );
        let (shared, warnings): (Vec<&str>, Vec<String>) = match mode {
            "single" => (vec!["announce", "sign", "release", "cargo", "npm"], vec![]),
            "lockstep" => (
                vec![],
                vec![
                    "workspace 'ws-core' skips announce, which a run without --workspace applies \
                     to no crate: the crates share one tag, so announce runs once for all of \
                     them; run `anodizer release --workspace ws-core` to skip it"
                        .to_string(),
                    "workspace 'ws-core' skips sign, which a run without --workspace applies to \
                     no crate: sign acts on every crate at once; run `anodizer release \
                     --workspace ws-core` to skip it"
                        .to_string(),
                    "workspace 'ws-core' skips npm, which a run without --workspace applies to \
                     no crate: the crates share one tag, so npm runs once for all of them; run \
                     `anodizer release --workspace ws-core` to skip it"
                        .to_string(),
                ],
            ),
            _ => (
                vec![],
                vec![
                    "workspace 'ws-core' skips sign, which a run without --workspace applies to \
                     no crate: sign acts on every crate at once; run `anodizer release \
                     --workspace ws-core` to skip it"
                        .to_string(),
                ],
            ),
        };
        assert_eq!(config.workspace_skip_shared(), shared, "{mode}");
        assert_eq!(capture.warn_messages(), warnings, "{mode}");
    }
}

/// Every root hook lane (`before:`, `after:`, `always:`, `on_error:`)
/// renders in the scope of a crate the run released: the release owner when
/// it was released, else the first released crate with a `release:` block.
/// An owner whose release was skipped, by its own `release.skip` or by its
/// workspace's `skip:`, lends neither its tag nor its URL, and a run that
/// released nothing renders the run's own variables with an empty
/// `ReleaseURL`. `ProjectName` is the config's `project_name` throughout,
/// and a single crate and a lockstep workspace render their one tag. An
/// owner whose `release.skip` holds in the config is left out by the
/// `before:` lane too, which runs before the release stage records it.
#[test]
fn every_root_hook_lane_renders_a_released_crates_scope_in_every_config_mode() {
    use anodizer_core::config::{HookEntry, HooksConfig};
    use anodizer_core::test_helpers::shell_script::{HookShell, read_output};
    use anodizer_core::test_helpers::tag_families::{
        SCOPE_MODES, in_workspaces, scope_mode_config, scope_mode_ctx, two_family_repo,
    };

    #[derive(Clone, Copy, Debug)]
    enum Case {
        OnlyAppReleases,
        OwnerReleaseSkipped,
        OwnerReleaseSkipInConfig,
        OwnerWorkspaceSkipsRelease,
        NothingReleased,
    }
    let shell = HookShell::on_this_host();
    let repo = two_family_repo();
    for mode in SCOPE_MODES {
        for case in [
            Case::OnlyAppReleases,
            Case::OwnerReleaseSkipped,
            Case::OwnerReleaseSkipInConfig,
            Case::OwnerWorkspaceSkipsRelease,
            Case::NothingReleased,
        ] {
            let out_dir = tempfile::tempdir().unwrap();
            let out = out_dir.path().join("lanes.txt");
            let lane = |name: &str| {
                Some(HooksConfig {
                    from_post: false,
                    hooks: Some(vec![HookEntry::Simple(shell.append_literal(
                        &format!(
                            "{name} {{{{ .ProjectName }}}} {{{{ .Tag }}}} {{{{ .Version }}}} \
                             url={{{{ .ReleaseURL }}}}"
                        ),
                        &out,
                    ))]),
                    post: None,
                })
            };
            let mut config = scope_mode_config(mode, |c| {
                if c.name == "app" || !matches!(case, Case::OnlyAppReleases) {
                    c.release = Some(Default::default());
                }
                if c.name == "core" && matches!(case, Case::OwnerReleaseSkipInConfig) {
                    c.release = Some(anodizer_core::config::ReleaseConfig {
                        skip: Some(anodizer_core::config::StringOrBool::Bool(true)),
                        ..Default::default()
                    });
                }
            });
            if matches!(case, Case::OwnerWorkspaceSkipsRelease) {
                config = in_workspaces(config, "core", &["release"]);
            }
            config.before = lane("before");
            config.after = lane("after");
            config.always = lane("always");
            config.on_error = lane("on_error");
            let mut ctx = scope_mode_ctx(repo.path(), config, Default::default());
            ctx.set_release_url("https://example.com/run");
            for name in ["core", "app"] {
                ctx.stage_outputs
                    .crate_release_urls
                    .insert(name.to_string(), format!("https://example.com/{name}"));
            }
            ctx.stage_outputs.release_skipped_crates = match case {
                Case::OwnerReleaseSkipped => vec!["core".to_string()],
                Case::NothingReleased => vec!["core".to_string(), "app".to_string()],
                _ => vec![],
            };
            let (log, capture) = StageLogger::with_capture("release", Verbosity::Quiet);
            let config = ctx.config.clone();
            crate::commands::helpers::run_root_before_hooks(&ctx, &config, false, &log).unwrap();
            if matches!(case, Case::OwnerReleaseSkipInConfig) {
                ctx.stage_outputs.release_skipped_crates = vec!["core".to_string()];
            }
            crate::commands::helpers::run_root_after_hooks(&ctx, &config, false, &log).unwrap();
            crate::commands::helpers::finish_with_always_hooks(&ctx, Ok(()), &log).unwrap();
            super::on_error::fire_release_on_error(&ctx, &anyhow::anyhow!("boom"), &log);

            let scope = match (mode, case) {
                ("per-crate", Case::NothingReleased) => "core-v1.0.0 1.0.0 url=",
                ("per-crate", _) => "app-v2.0.0 2.0.0 url=https://example.com/app",
                _ => "v1.0.0 1.0.0 url=https://example.com/run",
            };
            let expected: String = ["before", "after", "always", "on_error"]
                .iter()
                .map(|l| format!("{l} demo {scope}\n"))
                .collect();
            assert_eq!(read_output(&out).unwrap(), expected, "{mode} {case:?}");
            assert_eq!(capture.warn_count(), 0, "{mode} {case:?}");
        }
    }
}

#[test]
fn the_root_hook_line_quoted_in_the_hooks_docs_is_what_the_after_lane_renders() {
    use anodizer_core::config::HookEntry;
    use anodizer_core::test_helpers::spawn::git_test_ok;
    use anodizer_core::test_helpers::tag_families::scope_mode_ctx;

    let page = anodizer_core::test_helpers::docs_pages::read_docs_page("general/hooks.md");
    let section = page
        .split_once("the owner's tag is the one reported:")
        .expect("the root hook example")
        .1;
    let yaml = section
        .split_once("```yaml\n")
        .and_then(|(_, rest)| rest.split_once("```"))
        .expect("the example's yaml block")
        .0;
    let quoted: Vec<&str> = page
        .lines()
        .filter(|l| l.starts_with("release at core-v1.0.0 and cli-v2.0.0"))
        .collect();
    assert_eq!(quoted.len(), 1, "the page quotes the line once");
    let (head, expected) = quoted[0].split_once("after → ").expect("the after lane");
    let tags: Vec<&str> = head
        .trim()
        .trim_start_matches("release at ")
        .split(" and ")
        .collect();
    assert_eq!(tags, ["core-v1.0.0", "cli-v2.0.0"]);

    let mut config: Config = serde_yaml_ng::from_str(yaml).expect("the page's config loads");
    config.project_name = "mono".to_string();
    for c in &mut config.crates {
        c.path = ".".to_string();
    }
    let repo = tempfile::tempdir().unwrap();
    git_test_ok(repo.path(), &["init", "-q"]);
    git_test_ok(repo.path(), &["commit", "-q", "--allow-empty", "-m", "one"]);
    for tag in &tags {
        git_test_ok(repo.path(), &["tag", tag]);
    }
    let ctx = scope_mode_ctx(repo.path(), config, Default::default());
    let (log, capture) = StageLogger::with_capture("release", Verbosity::Quiet);
    let vars = crate::commands::helpers::root_hook_vars(&ctx, "after", &log);
    let hook = match &ctx.config.after.as_ref().unwrap().hooks.as_ref().unwrap()[0] {
        HookEntry::Simple(cmd) => cmd.clone(),
        other => panic!("the example's hook is a plain command, got {other:?}"),
    };
    let rendered = anodizer_core::template::render(&hook, &vars).unwrap();
    assert_eq!(rendered, expected.trim());
    assert_eq!(capture.warn_count(), 0);
}

/// The custom publishers leave out the artifacts of a crate whose workspace
/// skips `publish`, naming it once, when the crates tag separately; a run
/// whose crates share one tag hands every artifact on, and a run whose every
/// crate is left out runs no custom publisher.
#[test]
fn custom_publishers_leave_out_the_artifacts_of_a_crate_whose_workspace_skips_publish_in_every_config_mode()
 {
    use anodizer_core::artifact::{Artifact, ArtifactKind};
    use anodizer_core::test_helpers::tag_families::{
        SCOPE_MODES, in_workspaces, scope_mode_config,
    };
    for mode in SCOPE_MODES {
        for skipped in [vec!["core"], vec!["core", "app"]] {
            let mut config = scope_mode_config(mode, |_| {});
            let names: Vec<String> = config.crates.iter().map(|c| c.name.clone()).collect();
            config = in_workspaces(config, "", &[]);
            for ws in config.workspaces.as_mut().unwrap() {
                if skipped.contains(&ws.name.as_str()) {
                    ws.skip = vec!["publish".to_string()];
                }
            }
            let mut ctx = Context::new(config, ContextOptions::default());
            for name in names.iter().chain(std::iter::once(&String::new())) {
                ctx.artifacts.add(Artifact {
                    kind: ArtifactKind::Archive,
                    name: format!("{name}.tar.gz"),
                    path: format!("dist/{name}.tar.gz").into(),
                    target: Some("x86_64-unknown-linux-gnu".into()),
                    crate_name: name.clone(),
                    metadata: Default::default(),
                    size: None,
                });
            }
            let (log, capture) = anodizer_core::log::StageLogger::with_capture(
                "test",
                anodizer_core::log::Verbosity::Normal,
            );
            let kept = super::pipeline_run::custom_publisher_artifacts(&ctx, &log)
                .map(|a| a.into_iter().map(|a| a.crate_name).collect::<Vec<_>>());
            let lines = capture.printed_messages(anodizer_core::log::LogLevel::Status);
            let line = |c: &str| {
                format!("skipped custom publishers for crate '{c}' — workspace '{c}' skips publish")
            };
            match (mode, skipped.len()) {
                // The artifact owned by no crate is the release owner's,
                // `core`, the first crate of the repository.
                ("per-crate", 1) => {
                    assert_eq!(kept, Some(vec!["app".to_string()]), "{mode}");
                    assert_eq!(lines, [line("core")], "{mode}");
                }
                ("per-crate", _) => {
                    assert_eq!(kept, None, "{mode}");
                    assert_eq!(lines, [line("core"), line("app")], "{mode}");
                }
                _ => {
                    let mut all = names.clone();
                    all.push(String::new());
                    assert_eq!(kept, Some(all), "{mode} {skipped:?}");
                    assert!(lines.is_empty(), "{mode}: {lines:?}");
                }
            }
        }
    }
}

/// A run that releases only `core`, whose workspace skips `publish`, runs no
/// custom publisher, even for an artifact owned by no crate whose release
/// owner (`app`, first in the repository) the run does not release: the run
/// publishes nothing, as `--skip=publish` would. Single and lockstep runs
/// share one tag and hand every artifact on.
#[test]
fn custom_publishers_do_not_run_when_every_released_crate_skips_publish_in_every_config_mode() {
    use anodizer_core::artifact::{Artifact, ArtifactKind};
    use anodizer_core::test_helpers::tag_families::{
        SCOPE_MODES, in_workspaces, one_tagged_crate_repo, scope_mode_config, scope_mode_ctx,
    };
    let repo = one_tagged_crate_repo();
    for mode in SCOPE_MODES {
        let mut config = scope_mode_config(mode, |_| {});
        config.crates.reverse();
        let names: Vec<String> = config.crates.iter().map(|c| c.name.clone()).collect();
        let config = in_workspaces(config, "core", &["publish"]);
        assert_eq!(config.release_owner_crate_name(), names[0], "{mode}");
        let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
        for name in names.iter().chain(std::iter::once(&String::new())) {
            ctx.artifacts.add(Artifact {
                kind: ArtifactKind::Archive,
                name: format!("{name}.tar.gz"),
                path: format!("dist/{name}.tar.gz").into(),
                target: Some("x86_64-unknown-linux-gnu".into()),
                crate_name: name.clone(),
                metadata: Default::default(),
                size: None,
            });
        }
        let (log, capture) = anodizer_core::log::StageLogger::with_capture(
            "test",
            anodizer_core::log::Verbosity::Normal,
        );
        let kept = super::pipeline_run::custom_publisher_artifacts(&ctx, &log)
            .map(|a| a.into_iter().map(|a| a.crate_name).collect::<Vec<_>>());
        let lines = capture.printed_messages(anodizer_core::log::LogLevel::Status);
        if mode == "per-crate" {
            assert_eq!(kept, None, "{mode}");
            assert_eq!(
                lines,
                ["skipped custom publishers for crate 'core' — workspace 'core' skips publish"],
                "{mode}"
            );
        } else {
            let mut all = names.clone();
            all.push(String::new());
            assert_eq!(kept, Some(all), "{mode}");
            assert!(lines.is_empty(), "{mode}: {lines:?}");
        }
    }
}

/// A checkout whose `[workspace.package].version` is 0.1.0, with `core` and
/// (when `two_inherit`) `cli` taking it and `app` writing 0.5.0, and a
/// context whose HEAD carries `tags` (family template → tag).
fn inherited_tag_ctx(
    crates: &[(&str, &str)],
    two_inherit: bool,
    tags: &[(&str, &str)],
) -> (tempfile::TempDir, Context) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers=[\"core\",\"cli\",\"app\"]\n[workspace.package]\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    for (name, version) in [
        ("core", "version.workspace = true"),
        (
            "cli",
            if two_inherit {
                "version.workspace = true"
            } else {
                "version = \"0.1.0\""
            },
        ),
        ("app", "version = \"0.5.0\""),
    ] {
        std::fs::create_dir_all(root.join(name)).unwrap();
        anodizer_core::test_helpers::cargo_fixture::write_manifest(
            &root.join(name).join("Cargo.toml"),
            &format!("[package]\nname = \"{name}\"\n{version}\n"),
        );
    }
    let config = Config {
        project_name: "proj".into(),
        crates: crates
            .iter()
            .map(|(name, template)| CrateConfig {
                name: (*name).into(),
                path: (*name).into(),
                tag_template: Some((*template).into()),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    let mut ctx = Context::new(
        config,
        ContextOptions {
            project_root: Some(root.to_path_buf()),
            ..Default::default()
        },
    );
    for (family, tag) in tags {
        ctx.head_family_tags
            .insert((*family).to_string(), (*tag).to_string());
    }
    (tmp, ctx)
}

#[test]
fn a_tag_the_inherited_version_does_not_carry_is_refused_before_any_stage_in_every_config_mode() {
    let per_crate = [
        ("core", "core-v{{ Version }}"),
        ("cli", "cli-v{{ Version }}"),
        ("app", "app-v{{ Version }}"),
    ];
    let lockstep = [
        ("core", "v{{ Version }}"),
        ("cli", "v{{ Version }}"),
        ("app", "v{{ Version }}"),
    ];
    let single = [("core", "v{{ Version }}")];
    let conflict = |tagged: &str, siblings: &[&str]| {
        let tag = if tagged == "0.1.1" {
            format!("core-v{tagged}")
        } else {
            format!("v{tagged}")
        };
        format!(
            "cannot release crate 'core' at {tagged} from tag {tag}: {}",
            anodizer_core::config::inherited_tag_conflict(
                &tag,
                &anodizer_core::config::InheritedManifests {
                    member: "core/Cargo.toml".into(),
                    workspace: "Cargo.toml".into(),
                },
                "0.1.0",
                tagged,
                siblings,
            )
        )
    };
    let refused_with =
        |crates: &[(&str, &str)], two: bool, tags: &[(&str, &str)], scope: Option<&str>| {
            let (_tmp, mut ctx) = inherited_tag_ctx(crates, two, tags);
            if let Some(only) = scope {
                // A per-crate run scoped to one crate keeps the full list in the
                // record, as the workspace overlay does.
                ctx.config.record_repository_crates();
                ctx.config.crates.retain(|c| c.name == only);
            }
            let log = StageLogger::new("test", Verbosity::Quiet);
            run::refuse_a_tag_the_inherited_version_does_not_carry(&mut ctx, &log)
                .err()
                .map(|e| format!("{e:#}"))
        };
    let refused = |crates: &[(&str, &str)], two: bool, tags: &[(&str, &str)]| {
        refused_with(crates, two, tags, None)
    };

    // per-crate: core alone inherits.
    assert_eq!(
        refused(&per_crate, false, &[("core-v{{ Version }}", "core-v0.1.1")]),
        Some(conflict("0.1.1", &[]))
    );
    assert_eq!(
        refused(&per_crate, false, &[("core-v{{ Version }}", "core-v0.1.1")]).unwrap(),
        "cannot release crate 'core' at 0.1.1 from tag core-v0.1.1: tag core-v0.1.1 does not \
         carry [workspace.package].version 0.1.0 in Cargo.toml, which core/Cargo.toml builds through \
         `version.workspace = true`; set [workspace.package].version to 0.1.1, or release the \
         tag carrying 0.1.0"
    );
    // per-crate: cli inherits too, so the remedy names it.
    assert_eq!(
        refused(&per_crate, true, &[("core-v{{ Version }}", "core-v0.1.1")]),
        Some(conflict("0.1.1", &["cli"]))
    );
    // per-crate scoped to core alone: cli is still named, read from the
    // repository's full crate list.
    assert_eq!(
        refused_with(
            &per_crate,
            true,
            &[("core-v{{ Version }}", "core-v0.1.1")],
            Some("core")
        ),
        Some(conflict("0.1.1", &["cli"]))
    );
    // The tag the shared version carries, and a literal crate's own tag, pass.
    assert_eq!(
        refused(
            &per_crate,
            true,
            &[
                ("core-v{{ Version }}", "core-v0.1.0"),
                ("app-v{{ Version }}", "app-v0.9.0")
            ]
        ),
        None
    );
    // lockstep: a hand-made v0.2.0 over the shared 0.1.0.
    assert_eq!(
        refused(&lockstep, true, &[("v{{ Version }}", "v0.2.0")]),
        Some(conflict("0.2.0", &["cli"]))
    );
    assert_eq!(
        refused(&lockstep, true, &[("v{{ Version }}", "v0.1.0")]),
        None
    );
    // single crate.
    assert_eq!(
        refused(&single, false, &[("v{{ Version }}", "v0.2.0")]),
        Some(conflict("0.2.0", &[]))
    );
    assert_eq!(refused(&single, false, &[]), None);
}

/// Where a tag family's newest tag `tools-v0.3.0` is held for
/// [`every_reader_gives_a_tag_family_one_newest_tag_wherever_it_is_held`].
#[derive(Clone, Copy, Debug)]
enum NewestHeld {
    /// Made in this clone, never pushed; the remote is listed.
    LocalOnly,
    /// Pushed by another clone; this one has not fetched it.
    RemoteOnly,
    Both,
    /// This clone has no remote; the tag is local.
    NoRemote,
    /// The remote cannot be listed; the tag is local.
    UnreachableLocal,
    /// The remote cannot be listed and only it holds the tag.
    UnreachableRemoteOnly,
    /// No such tag anywhere.
    Nowhere,
}

/// A lockstep checkout of `members` (each taking `[workspace.package].version
/// = "0.1.0"`) with `v0.1.0`, `tools-v0.1.0` and `app-v0.1.0` pushed to a
/// bare `origin`, a `feat:` commit after them, and `tools-v0.3.0` placed as
/// `held` says. Returns the directory holding both and the clone.
fn family_agreement_checkout(
    yaml: &str,
    members: &[&str],
    held: NewestHeld,
) -> (tempfile::TempDir, std::path::PathBuf) {
    use anodizer_core::test_helpers::git_test_ok;
    let parent = tempfile::tempdir().expect("tempdir");
    let bare = parent.path().join("origin.git");
    std::fs::create_dir_all(&bare).unwrap();
    git_test_ok(&bare, &["init", "-q", "--bare"]);
    let work = parent.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    anodizer_core::test_helpers::init_git_repo_with_commits(&work, &["initial"]);
    git_test_ok(&work, &["tag", "tools-v0.1.0"]);
    if members.contains(&"app") {
        git_test_ok(&work, &["tag", "app-v0.1.0"]);
    }
    let quoted: Vec<String> = members.iter().map(|m| format!("\"{m}\"")).collect();
    std::fs::write(
        work.join("Cargo.toml"),
        format!(
            "[workspace]\nmembers = [{}]\nresolver = \"2\"\n[workspace.package]\nversion = \"0.1.0\"\n",
            quoted.join(", ")
        ),
    )
    .unwrap();
    for name in members {
        std::fs::create_dir_all(work.join(name).join("src")).unwrap();
        anodizer_core::test_helpers::cargo_fixture::write_manifest(
            &work.join(name).join("Cargo.toml"),
            &format!(
                "[package]\nname = \"{name}\"\nversion.workspace = true\nedition = \"2021\"\n"
            ),
        );
        std::fs::write(work.join(name).join("src/lib.rs"), "").unwrap();
    }
    std::fs::write(work.join(".anodizer.yaml"), yaml).unwrap();
    git_test_ok(&work, &["add", "-A"]);
    git_test_ok(&work, &["commit", "-q", "-m", "feat: core thing"]);
    git_test_ok(
        &work,
        &[
            "remote",
            "add",
            "origin",
            bare.to_str().expect("utf-8 path"),
        ],
    );
    git_test_ok(
        &work,
        &["push", "-q", "origin", "HEAD:refs/heads/main", "--tags"],
    );
    let unreachable = parent.path().join("missing.git");
    let unreachable = unreachable.to_str().expect("utf-8 path");
    let tag = |args: &[&str]| git_test_ok(&work, args);
    match held {
        NewestHeld::LocalOnly => tag(&["tag", "tools-v0.3.0"]),
        NewestHeld::RemoteOnly => {
            tag(&["tag", "tools-v0.3.0"]);
            tag(&["push", "-q", "origin", "tools-v0.3.0"]);
            tag(&["tag", "-d", "tools-v0.3.0"]);
        }
        NewestHeld::Both => {
            tag(&["tag", "tools-v0.3.0"]);
            tag(&["push", "-q", "origin", "tools-v0.3.0"]);
        }
        NewestHeld::NoRemote => {
            tag(&["tag", "tools-v0.3.0"]);
            tag(&["remote", "remove", "origin"]);
        }
        NewestHeld::UnreachableLocal => {
            tag(&["tag", "tools-v0.3.0"]);
            tag(&["remote", "set-url", "origin", unreachable]);
        }
        NewestHeld::UnreachableRemoteOnly => {
            tag(&["tag", "tools-v0.3.0"]);
            tag(&["push", "-q", "origin", "tools-v0.3.0"]);
            tag(&["tag", "-d", "tools-v0.3.0"]);
            tag(&["remote", "set-url", "origin", unreachable]);
        }
        NewestHeld::Nowhere => {}
    }
    (parent, work)
}

/// The make_latest each write of `anodizer promote --to stable --version
/// <tag>` sent, run live against a loopback GitHub over `config` in `repo`.
fn promote_make_latest_sent(
    mut config: Config,
    repo: &std::path::Path,
    tag: &'static str,
) -> Vec<Option<String>> {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use anodizer_core::config::GitHubUrlsConfig;
    use anodizer_core::test_helpers::scripted_responder::{
        ScriptedRoute, spawn_scripted_responder_with,
    };
    let (addr, requests) = spawn_scripted_responder_with(move |addr| {
        let release = serde_json::json!({
            "id": 7,
            "node_id": "RL_7",
            "tag_name": tag,
            "target_commitish": "main",
            "name": tag,
            "draft": false,
            "prerelease": true,
            "created_at": "2026-10-15T14:20:49Z",
            "published_at": null,
            "author": null,
            "assets": [],
            "tarball_url": null,
            "zipball_url": null,
            "body": null,
            "url": format!("http://{addr}/repos/o/r/releases/7"),
            "html_url": format!("http://{addr}/o/r/releases/7"),
            "assets_url": format!("http://{addr}/repos/o/r/releases/7/assets"),
            "upload_url": format!("http://{addr}/upload/7{{?name,label}}"),
        })
        .to_string();
        let ok: &'static str = Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{release}",
                release.len()
            )
            .into_boxed_str(),
        );
        vec![
            ScriptedRoute {
                method: "GET",
                path_pattern: Box::leak(format!("/repos/o/r/releases/tags/{tag}").into_boxed_str()),
                response: ok,
                times: None,
            },
            ScriptedRoute {
                method: "PATCH",
                path_pattern: "/repos/o/r/releases/7",
                response: ok,
                times: None,
            },
        ]
    });
    let base = format!("http://{addr}");
    config.github_urls = Some(GitHubUrlsConfig {
        api: Some(base.clone()),
        upload: Some(base.clone()),
        download: Some(base),
        skip_tls_verify: None,
    });
    let ctx = Context::new(
        config,
        ContextOptions {
            project_root: Some(repo.to_path_buf()),
            ..Default::default()
        },
    );
    let opts = crate::commands::promote::PromoteOpts {
        to: "stable".to_string(),
        from: None,
        publishers: Vec::new(),
        version: Some(tag.to_string()),
        from_run: None,
        dry_run: false,
        config_override: None,
        verbose: false,
        debug: false,
        quiet: true,
    };
    crate::commands::promote::promote_in(&ctx, &opts).expect("the flip");
    requests
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.method == "PATCH")
        .map(|r| {
            let json: serde_json::Value = serde_json::from_str(&r.body).expect("JSON body");
            json.get("make_latest")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
        .collect()
}

/// A tag family's newest tag is one answer for every reader: `anodizer tag`
/// refuses a shared bump below it, `check config` warns about it, the
/// release of an older tag of the family is sent `make_latest: false`, and
/// a promote of that tag flips it with `false`, whether the tag is held only
/// by the remote, by both, by a clone with no remote or by a clone whose
/// remote cannot be listed (with one warning saying so). A tag only this
/// clone holds beside a listed remote is counted by none, since the remote's
/// names decide: `check config` names it in its local-only warning, and the
/// older tag takes latest. A tag only an unreachable remote holds is seen by
/// none, and a family with no newer tag is refused and warned by none and
/// takes latest. In a
/// lockstep workspace of two families, of three, and in a `workspaces:`
/// group sharing the version; the owner `core` skips its release so the
/// `tools` family owns latest.
#[test]
fn every_reader_gives_a_tag_family_one_newest_tag_wherever_it_is_held() {
    let entry = |indent: &str, name: &str, family: &str, release: &str| {
        let release = release
            .lines()
            .map(|l| format!("{indent}  {l}\n"))
            .collect::<String>();
        format!(
            "{indent}- name: {name}\n{indent}  path: {name}\n{indent}  tag_template: \"{family}{{{{ Version }}}}\"\n{release}"
        )
    };
    let block = |extra: &str| {
        format!(
            "release:\n  github: {{ owner: o, name: r, token: t }}\n  draft: false\n  {extra}\n"
        )
    };
    let core = |indent: &str| entry(indent, "core", "v", &block("skip: true"));
    let tools = |indent: &str| entry(indent, "tools", "tools-v", &block("make_latest: auto"));
    let two = format!("project_name: proj\ncrates:\n{}{}", core("  "), tools("  "));
    let three = format!("{two}{}", entry("  ", "app", "app-v", ""));
    let group = format!(
        "project_name: proj\nworkspaces:\n  - name: all\n    crates:\n{}{}",
        core("      "),
        tools("      ")
    );
    let shapes: [(&str, &str, &[&str], bool); 3] = [
        ("two families", &two, &["core", "tools"], false),
        ("three families", &three, &["core", "tools", "app"], false),
        ("workspaces group", &group, &["core", "tools"], true),
    ];
    const REMOTE_ONLY: &str = " on the remote, which this clone has not fetched (git fetch --tags)";
    let local_only = "tag family 'tools-v{{ Version }}' holds tools-v0.3.0 in this clone only, \
                      not on the remote; the remote's tags decide the shared version, so it is \
                      not counted; if it was withdrawn on the remote, delete it here with git \
                      tag -d tools-v0.3.0";
    let cases: [(NewestHeld, Option<&str>, bool); 7] = [
        (NewestHeld::LocalOnly, None, false),
        (NewestHeld::RemoteOnly, Some(REMOTE_ONLY), false),
        (NewestHeld::Both, Some(""), false),
        (NewestHeld::NoRemote, Some(""), false),
        (NewestHeld::UnreachableLocal, Some(""), true),
        (NewestHeld::UnreachableRemoteOnly, None, true),
        (NewestHeld::Nowhere, None, false),
    ];
    for (shape, yaml, members, group) in shapes {
        for (held, seen, unreachable) in cases {
            let what = format!("{shape}, {held:?}");
            let (_parent, work) = family_agreement_checkout(yaml, members, held);
            let config: Config = serde_yaml_ng::from_str(yaml).expect("the config");

            let tagged = crate::commands::tag::run(crate::commands::tag::TagOpts {
                dry_run: true,
                quiet: true,
                config_override: Some(work.join(".anodizer.yaml")),
                ..Default::default()
            });
            let warnings = crate::commands::tag::families_ahead_warnings(&config, &work);
            let unreadable: Vec<&String> = warnings
                .iter()
                .filter(|w| w.starts_with("could not list tags on remote 'origin'"))
                .collect();
            assert_eq!(
                unreadable.len(),
                usize::from(unreachable),
                "{what}: {warnings:?}"
            );
            let ahead: Vec<&String> = warnings
                .iter()
                .filter(|w| w.starts_with("tag family "))
                .collect();
            let release = make_latest_sent(&{
                anodizer_core::test_helpers::git_test_ok(&work, &["tag", "tools-v0.2.0"]);
                release_requests_in_mode(
                    config.clone(),
                    "tools",
                    "tools-v0.2.0",
                    &work,
                    false,
                    false,
                )
            });
            let promoted = promote_make_latest_sent(config, &work, "tools-v0.2.0");
            match seen {
                Some(where_held) => {
                    let refusal = format!(
                        "cannot tag version 0.2.0: tag family 'tools-v{{{{ Version }}}}' already \
                         holds tools-v0.3.0{where_held}; set [workspace.package].version above \
                         0.3.0{}",
                        if group { "" } else { ", or pass --version" }
                    );
                    let err = format!("{:#}", tagged.expect_err(&format!("{what}: tag refuses")));
                    assert!(err.contains(&refusal), "{what}: {err}");
                    assert_eq!(
                        ahead,
                        [&format!(
                            "tag family 'tools-v{{{{ Version }}}}' already holds \
                             tools-v0.3.0{where_held}, above the shared version 0.1.0: \
                             `anodizer tag` refuses a shared bump that does not pass it; set \
                             [workspace.package].version above 0.3.0{}",
                            if group { "" } else { ", or pass --version" }
                        )],
                        "{what}: check config"
                    );
                    assert_eq!(
                        release,
                        [
                            ("POST".to_string(), Some("false".to_string())),
                            ("PATCH".to_string(), Some("false".to_string())),
                        ],
                        "{what}: the release below the newest tag stays off latest"
                    );
                    assert_eq!(promoted, [Some("false".to_string())], "{what}: promote");
                }
                None => {
                    tagged.unwrap_or_else(|e| panic!("{what}: tag passes: {e:#}"));
                    let expected: &[&str] = if matches!(held, NewestHeld::LocalOnly) {
                        &[local_only]
                    } else {
                        &[]
                    };
                    assert_eq!(ahead, expected, "{what}: check config");
                    assert_eq!(
                        release,
                        [
                            ("POST".to_string(), None),
                            ("PATCH".to_string(), Some("true".to_string())),
                        ],
                        "{what}: the family's newest release takes latest"
                    );
                    assert_eq!(promoted, [Some("true".to_string())], "{what}: promote");
                }
            }
        }
    }
}
