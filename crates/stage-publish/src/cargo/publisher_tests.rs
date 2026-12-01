//! Tests for the [`CargoPublisher`] adapter.

// Tests

use super::*;
use anodizer_core::test_helpers::TestContextBuilder;
use anodizer_core::{PreflightCheck, Publisher, PublisherGroup};

#[test]
fn cargo_publisher_classification() {
    let p = CargoPublisher::new();
    assert_eq!(p.name(), "cargo");
    assert_eq!(p.group(), PublisherGroup::Submitter);
    assert!(p.required());
    assert_eq!(p.rollback_scope_needed(), Some("CARGO_REGISTRY_TOKEN yank"));
}

/// A cargo block registered with `skip: true` is fully inactive: dispatch
/// must record it as `Skipped(ConfigSkipped)` before `run()` fires, never
/// let `run()`'s own "nothing active" path silently report success.
#[test]
fn config_fully_inactive_true_when_only_entry_skips() {
    use anodizer_core::config::{CargoPublishConfig, CrateConfig, PublishConfig, StringOrBool};

    let crate_cfg = CrateConfig {
        name: "onlycrate".into(),
        publish: Some(PublishConfig {
            cargo: Some(CargoPublishConfig {
                skip: Some(StringOrBool::Bool(true)),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let ctx = TestContextBuilder::new().crates(vec![crate_cfg]).build();

    assert!(
        CargoPublisher::new().config_fully_inactive(&ctx),
        "the only cargo entry is skip:true — the publisher must report fully inactive"
    );
}

/// `--crate x` selects only the skip:true entry; an active sibling `y`
/// outside the selection must not keep the publisher live — the predicate
/// has to agree with what `run()` would actually publish for the selected
/// scope, not the whole crate universe.
#[test]
fn config_fully_inactive_true_when_selected_crate_is_skipped_sibling_active() {
    use anodizer_core::config::{CargoPublishConfig, CrateConfig, PublishConfig, StringOrBool};

    let skipped = CrateConfig {
        name: "x".into(),
        publish: Some(PublishConfig {
            cargo: Some(CargoPublishConfig {
                skip: Some(StringOrBool::Bool(true)),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let active = CrateConfig {
        name: "y".into(),
        publish: Some(PublishConfig {
            cargo: Some(CargoPublishConfig::default()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let ctx = TestContextBuilder::new()
        .crates(vec![skipped, active])
        .selected_crates(vec!["x".to_string()])
        .build();

    assert!(
        CargoPublisher::new().config_fully_inactive(&ctx),
        "--crate x selects only the skip:true entry; active sibling y is out of scope \
         and must not keep the publisher live"
    );
}

/// The active-entries predicate must see crates nested under
/// `workspaces[].crates`, not just top-level `crates:` — `crate_universe()`
/// merges both homes, so a workspace-nested crate's ACTIVE cargo block
/// keeps the publisher live even when top-level `crates:` is empty.
#[test]
fn config_fully_inactive_sees_workspace_nested_crates() {
    use anodizer_core::config::{CargoPublishConfig, CrateConfig, PublishConfig, WorkspaceConfig};

    let nested = CrateConfig {
        name: "nested".into(),
        publish: Some(PublishConfig {
            cargo: Some(CargoPublishConfig::default()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let workspace = WorkspaceConfig {
        name: "ws-a".into(),
        crates: vec![nested],
        ..Default::default()
    };
    let ctx = TestContextBuilder::new()
        .workspaces(vec![workspace])
        .build();

    assert!(
        !CargoPublisher::new().config_fully_inactive(&ctx),
        "an active cargo block nested under workspaces[].crates must be seen via \
         crate_universe() — a `.crates`-only read would miss it and wrongly report \
         fully inactive"
    );
}

/// The yank invocation injects the supplied token as a `CARGO_REGISTRY_TOKEN`
/// ENV pair — never on the argv (which would leak it into the process list).
#[test]
fn build_yank_invocation_injects_token_via_env_not_argv() {
    let t = CargoYankTarget {
        name: "mycrate".into(),
        version: "1.2.3".into(),
        registry: None,
        index: None,
    };
    let (args, env) = build_yank_invocation(&t, Some("cio-minted-abc"));
    assert_eq!(
        args,
        vec!["yank", "--version", "1.2.3", "mycrate"],
        "argv must carry no credential"
    );
    assert!(
        !args.iter().any(|a| a.contains("cio-minted-abc")),
        "token must never appear on argv: {args:?}"
    );
    assert_eq!(
        env,
        Some((
            "CARGO_REGISTRY_TOKEN".to_string(),
            "cio-minted-abc".to_string()
        )),
        "token must be injected via the CARGO_REGISTRY_TOKEN env pair"
    );
}

/// No token (ambient inherit) and an empty token both yield no env pair, so the
/// yank inherits the process env unchanged.
#[test]
fn build_yank_invocation_no_env_pair_without_token() {
    let t = CargoYankTarget {
        name: "c".into(),
        version: "0.1.0".into(),
        registry: Some("custom".into()),
        index: None,
    };
    let (args, env) = build_yank_invocation(&t, None);
    assert!(env.is_none(), "None token must yield no env pair");
    assert!(
        args.contains(&"--registry".to_string()) && args.contains(&"custom".to_string()),
        "registry flag must be threaded: {args:?}"
    );
    let (_, empty_env) = build_yank_invocation(&t, Some(""));
    assert!(empty_env.is_none(), "empty token must yield no env pair");
}

#[test]
fn run_start_message_names_selected_total() {
    let msg = run_start_message(3);
    assert!(msg.starts_with("starting cargo publish"), "{msg}");
    assert!(msg.contains("3 selected"), "{msg}");
}

#[test]
fn run_per_crate_start_message_names_crate() {
    let msg = run_per_crate_start_message("demo");
    assert!(msg.starts_with("starting per-crate cargo publish"), "{msg}");
    assert!(msg.contains("'demo'"), "{msg}");
}

#[test]
fn run_done_message_reports_considered_count() {
    let msg = crate::publisher_helpers::run_done_message("cargo", 2);
    assert!(msg.starts_with("finished cargo publish"), "{msg}");
    assert!(msg.contains("2 configured crates considered"), "{msg}");
}

#[test]
fn run_no_eligible_crates_warning_names_remediation() {
    let msg = crate::publisher_helpers::run_no_eligible_crates_warning("cargo", 5);
    assert!(msg.starts_with("cargo publisher registered"), "{msg}");
    assert!(msg.contains("0 of 5 effective"), "{msg}");
    assert!(msg.contains("nothing pushed"), "{msg}");
    assert!(msg.contains("--crate"), "{msg}");
    assert!(msg.contains("--all"), "{msg}");
}

/// Points the crates.io token probe at the refusing address, behind the
/// network guard, for the life of the guards, so a preflight test that
/// expects no probe cannot reach crates.io if the short-circuit it relies on
/// changes. The tuple drops in order, so the env lock is released last.
fn crates_io_api_refused() -> (
    anodizer_core::test_helpers::env::EnvGuard,
    anodizer_core::test_helpers::env::EnvGuard,
    anodizer_core::test_helpers::network_guard::OfflineProcess,
    anodizer_core::test_helpers::env::EnvLock,
) {
    use anodizer_core::test_helpers::env::{EnvGuard, env_mutex};
    let lock = env_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let offline = anodizer_core::test_helpers::network_guard::offline_process();
    let harness = EnvGuard::set("ANODIZE_TEST_HARNESS", "1");
    let base = EnvGuard::set(
        "ANODIZER_TEST_CRATES_IO_API_BASE",
        format!(
            "http://{}",
            anodizer_core::test_helpers::refusing_addr::refusing_addr()
        ),
    );
    (harness, base, offline, lock)
}

#[test]
fn cargo_preflight_passes_when_unconfigured() {
    // No `publish.cargo` block ⇒ the token-validity probe is skipped
    // (nothing to publish), so no network round-trip occurs. The live
    // 401⇒Blocker / 2xx⇒Pass mapping is covered by
    // `publisher_preflight::tests::token_auth_*`.
    let _api = crates_io_api_refused();
    let ctx = TestContextBuilder::new().build();
    let p = CargoPublisher::new();
    assert!(matches!(
        p.preflight(&ctx).expect("preflight ok"),
        PreflightCheck::Pass
    ));
}

#[test]
fn cargo_preflight_skips_crates_io_probe_for_alternate_registry() {
    use anodizer_core::config::{CargoPublishConfig, CrateConfig, PublishConfig};

    // A non-default registry publishes with `CARGO_REGISTRIES_<NAME>_TOKEN`,
    // NOT the crates.io `CARGO_REGISTRY_TOKEN` this probe presents. Even
    // with a token present, the crates.io `/me` probe must be skipped
    // (returns Pass without a network hit) so a private-registry release is
    // never false-Blockered.
    let crate_cfg = CrateConfig {
        name: "mytool".to_string(),
        publish: Some(PublishConfig {
            cargo: Some(CargoPublishConfig {
                registry: Some("my-corp".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let _api = crates_io_api_refused();
    let ctx = TestContextBuilder::new()
        .project_name("mytool")
        .crates(vec![crate_cfg])
        .env("CARGO_REGISTRY_TOKEN", "present-but-for-another-registry")
        .build();
    let p = CargoPublisher::new();
    assert!(matches!(
        p.preflight(&ctx).expect("preflight ok"),
        PreflightCheck::Pass
    ));
}

#[test]
fn cargo_preflight_accepts_cookie_only_and_scope_denials_from_crates_io() {
    use anodizer_core::config::{CargoPublishConfig, CrateConfig, PublishConfig};
    use anodizer_core::test_helpers::env::{EnvGuard, env_mutex};
    use anodizer_core::test_helpers::responder::spawn_oneshot_http_responder;

    // crates.io authenticates the token before endpoint policy, so a 403
    // whose body is the cookie-only or endpoint-scope denial proves the
    // token is real and MUST NOT block the release as a Blocker. `authentication
    // failed` (unknown/expired token) stays a Blocker.
    let bodies: &[(&str, bool)] = &[
        (
            r#"{"errors":[{"detail":"this action can only be performed on the crates.io website"}]}"#,
            true,
        ),
        (
            r#"{"errors":[{"detail":"this token does not have the required permissions to perform this action"}]}"#,
            true,
        ),
        (r#"{"errors":[{"detail":"authentication failed"}]}"#, false),
    ];
    let _g = env_mutex().lock().unwrap_or_else(|e| e.into_inner());
    let _offline = anodizer_core::test_helpers::network_guard::offline_process();
    let _harness = EnvGuard::set("ANODIZE_TEST_HARNESS", "1");
    for (body, expect_pass) in bodies {
        let resp: &'static str = Box::leak(
                format!(
                    "HTTP/1.1 403 Forbidden\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .into_boxed_str(),
            );
        let (addr, _calls) = spawn_oneshot_http_responder(vec![resp]);
        let _base = EnvGuard::set("ANODIZER_TEST_CRATES_IO_API_BASE", format!("http://{addr}"));
        let ctx = TestContextBuilder::new()
            .project_name("mytool")
            .crates(vec![CrateConfig {
                name: "mytool".to_string(),
                publish: Some(PublishConfig {
                    cargo: Some(CargoPublishConfig::default()),
                    ..Default::default()
                }),
                ..Default::default()
            }])
            .env("CARGO_REGISTRY_TOKEN", "cio-test-token")
            .build();
        let check = CargoPublisher::new().preflight(&ctx).expect("preflight ok");
        if *expect_pass {
            assert!(
                matches!(check, PreflightCheck::Pass),
                "body {body}: {check:?}"
            );
        } else {
            assert!(
                matches!(&check, PreflightCheck::Blocker(m) if m.contains("token invalid")),
                "body {body}: {check:?}"
            );
        }
    }
}

#[test]
fn first_published_crate_prefers_project_name_match() {
    use anodizer_core::config::{CargoPublishConfig, CrateConfig, PublishConfig};

    let with_cargo = |name: &str| CrateConfig {
        name: name.to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        publish: Some(PublishConfig {
            cargo: Some(CargoPublishConfig::default()),
            ..Default::default()
        }),
        ..Default::default()
    };
    // Iteration order: util crate is first, but project_name matches
    // the marquee crate later in the list — the helper MUST prefer
    // the project_name match instead of first-iterated.
    let ctx = TestContextBuilder::new()
        .project_name("anodizer")
        .crates(vec![with_cargo("anodizer-util"), with_cargo("anodizer")])
        .populate_git_vars(true)
        .build();

    let r = first_published_crate(&ctx).expect("eligible crate");
    assert_eq!(r.name, "anodizer");
}

#[test]
fn first_published_crate_falls_back_to_first_when_no_project_match() {
    use anodizer_core::config::{CargoPublishConfig, CrateConfig, PublishConfig};

    let with_cargo = |name: &str| CrateConfig {
        name: name.to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        publish: Some(PublishConfig {
            cargo: Some(CargoPublishConfig::default()),
            ..Default::default()
        }),
        ..Default::default()
    };
    // project_name doesn't match ANY eligible crate; fall back to
    // first-iterated to preserve historical behaviour.
    let ctx = TestContextBuilder::new()
        .project_name("ghost")
        .crates(vec![with_cargo("anodizer-util"), with_cargo("anodizer")])
        .populate_git_vars(true)
        .build();

    let r = first_published_crate(&ctx).expect("eligible crate");
    assert_eq!(r.name, "anodizer-util");
}

#[test]
fn cargo_publisher_emits_visible_work_when_configured() {
    use crate::testing::assert_publisher_visible_work_contract;
    use anodizer_core::config::{CargoPublishConfig, CrateConfig, PublishConfig};

    let cargo_crate = CrateConfig {
        name: "demo".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        publish: Some(PublishConfig {
            cargo: Some(CargoPublishConfig::default()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut ctx = TestContextBuilder::new()
        .crates(vec![cargo_crate])
        .selected_crates(vec!["demo".to_string()])
        .dry_run(true)
        .build();
    let p = CargoPublisher::new();
    assert_publisher_visible_work_contract(&p, &mut ctx);
}

/// The evidence's primary crate carries that crate's own version: its tag's
/// version when the crates tag separately, else the run's.
#[test]
fn the_primary_published_crate_carries_its_own_version_in_every_config_mode() {
    use anodizer_core::config::{CargoPublishConfig, PublishConfig};
    use anodizer_core::test_helpers::tag_families::{
        SCOPE_MODES, scope_mode_config, scope_mode_ctx, scope_mode_version, two_family_repo,
    };
    let repo = two_family_repo();
    for mode in SCOPE_MODES {
        let config = scope_mode_config(mode, |c| {
            c.publish = Some(PublishConfig {
                cargo: Some(CargoPublishConfig::default()),
                ..Default::default()
            });
        });
        let mut ctx = scope_mode_ctx(repo.path(), config, Default::default());
        ctx.config.project_name = "app".to_string();
        let r = first_published_crate(&ctx).expect(mode);
        assert_eq!(
            (r.name.as_str(), r.version.as_str()),
            ("app", scope_mode_version(mode, "app")),
            "{mode}"
        );
    }
}
