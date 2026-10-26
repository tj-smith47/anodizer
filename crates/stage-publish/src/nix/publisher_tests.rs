//! Tests for the Nix publisher's open-PR reconcile probe.

use anodizer_core::config::{
    CrateConfig, NixConfig, PublishConfig, PullRequestBaseConfig, PullRequestConfig,
    RepositoryConfig,
};
use anodizer_core::log::{StageLogger, Verbosity};
use anodizer_core::test_helpers::TestContextBuilder;

use super::publisher::build_nix_reconcile_target;

fn nix_crate(name: &str, repo: Option<RepositoryConfig>, overlay: Option<&str>) -> CrateConfig {
    CrateConfig {
        name: name.to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        publish: Some(PublishConfig {
            nix: Some(NixConfig {
                repository: repo,
                name: overlay.map(str::to_string),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn fork_repo() -> RepositoryConfig {
    RepositoryConfig {
        owner: Some("acme".to_string()),
        name: Some("nur-packages".to_string()),
        ..Default::default()
    }
}

fn nix_target(
    ctx: &anodizer_core::context::Context,
    crate_name: &str,
) -> Option<crate::util::PrReconcileTarget> {
    let log = StageLogger::new("nix", Verbosity::Quiet);
    build_nix_reconcile_target(ctx, crate_name, &log).expect("builder ok")
}

#[test]
fn build_nix_reconcile_target_probes_the_pull_request_base_not_the_fork() {
    let mut repo = fork_repo();
    repo.pull_request = Some(PullRequestConfig {
        enabled: Some(true),
        base: Some(PullRequestBaseConfig {
            owner: Some("nixos-org".to_string()),
            name: Some("nixpkgs".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    });
    let ctx = TestContextBuilder::new()
        .crates(vec![nix_crate("x", Some(repo), None)])
        .build();
    let t = nix_target(&ctx, "x").expect("target built");
    // run() submits base-else-fork; probing the bare fork searches a repo the
    // PR never ends up in, so reconcile would re-open a duplicate.
    assert_eq!(t.upstream_owner, "nixos-org");
    assert_eq!(t.upstream_repo, "nixpkgs");
}

#[test]
fn build_nix_reconcile_target_falls_back_to_the_fork_when_no_base_is_set() {
    let ctx = TestContextBuilder::new()
        .crates(vec![nix_crate("x", Some(fork_repo()), None)])
        .build();
    let t = nix_target(&ctx, "x").expect("target built");
    assert_eq!(t.upstream_owner, "acme");
    assert_eq!(t.upstream_repo, "nur-packages");
}

#[test]
fn build_nix_reconcile_target_title_is_sourced_from_the_submitter() {
    let ctx = TestContextBuilder::new()
        .crates(vec![nix_crate("x", Some(fork_repo()), None)])
        .build();
    let t = nix_target(&ctx, "x").expect("target built");
    // A probe that re-derives the title drifts silently from the submitter and
    // reports Complete for a PR that was never opened.
    assert_eq!(
        t.title,
        crate::nix::publish::build::pr_title(&t.package, &t.version)
    );
}

#[test]
fn build_nix_reconcile_target_defaults_the_overlay_name_to_the_crate_name() {
    let ctx = TestContextBuilder::new()
        .crates(vec![nix_crate("mytool", Some(fork_repo()), None)])
        .build();
    assert_eq!(
        nix_target(&ctx, "mytool").expect("target").package,
        "mytool"
    );
}

#[test]
fn build_nix_reconcile_target_renders_a_templated_overlay_name() {
    let ctx = TestContextBuilder::new()
        .crates(vec![nix_crate(
            "x",
            Some(fork_repo()),
            Some("{{ .ProjectName }}-unstable"),
        )])
        .build();
    let t = nix_target(&ctx, "x").expect("target built");
    assert!(!t.package.contains("{{"), "unrendered name: {}", t.package);
    assert!(t.package.ends_with("-unstable"), "got {}", t.package);
}

#[test]
fn build_nix_reconcile_target_without_a_repository_is_none() {
    let ctx = TestContextBuilder::new()
        .crates(vec![nix_crate("x", None, None)])
        .build();
    assert!(
        nix_target(&ctx, "x").is_none(),
        "no owner/name means no probe coordinates; run() owns the diagnostics"
    );
}

#[test]
fn a_nix_repository_on_an_enterprise_host_is_searched_through_the_configured_api_in_every_config_mode()
 {
    use crate::enterprise_host_tests::{ENTERPRISE_API, enterprise_ctx};
    for mode in anodizer_core::test_helpers::tag_families::SCOPE_MODES {
        let (_repo, ctx) = enterprise_ctx(mode, |c| {
            c.publish = nix_crate(&c.name, Some(fork_repo()), None).publish;
        });
        let t = nix_target(&ctx, "app").expect("target built");
        assert_eq!(t.api_base, ENTERPRISE_API, "mode {mode}");
    }
}

/// A nix on an Enterprise host is cloned, pushed to and asked for its
/// pull request on that host: every request of the publish names it, and
/// the `ANODIZER_GITHUB_API_BASE` host gets none.
#[cfg(unix)]
#[test]
#[serial_test::serial(path_env)]
fn every_request_of_a_nix_repository_publish_on_an_enterprise_host_reaches_that_host_in_every_config_mode()
 {
    use crate::enterprise_host_tests::{
        assert_every_request_reached_the_forge, forge_ctx, pull_request_routes,
    };
    use anodizer_core::test_helpers::git_forge::spawn_git_forge;
    let tools = anodizer_core::test_helpers::fake_tool::FakeToolDir::new();
    tools.tool("gh").exit(1).install();
    let _path = tools.activate();
    let _offline = anodizer_core::test_helpers::network_guard::offline_process();
    for mode in anodizer_core::test_helpers::tag_families::SCOPE_MODES {
        let forge = spawn_git_forge(
            &[
                ("acme/nur-packages", "main"),
                ("upstream/nur-packages", "main"),
            ],
            pull_request_routes,
        );
        let (hook, hook_log) =
            anodizer_core::test_helpers::scripted_responder::spawn_scripted_responder(vec![]);
        let (_repo, mut ctx) = forge_ctx(mode, &forge, hook, |c| {
            let repo = anodizer_core::config::RepositoryConfig {
                owner: Some("acme".to_string()),
                name: Some("nur-packages".to_string()),
                branch: Some("main".to_string()),
                token: Some("ghp_test".to_string()),
                pull_request: Some(anodizer_core::config::PullRequestConfig {
                    enabled: Some(true),
                    base: Some(anodizer_core::config::PullRequestBaseConfig {
                        owner: Some("upstream".to_string()),
                        name: Some("nur-packages".to_string()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            };
            c.publish = nix_crate(&c.name, Some(repo), None).publish;
        });
        let log = anodizer_core::log::StageLogger::new("nix", anodizer_core::log::Verbosity::Quiet);
        let pushed = super::publish_to_nix(&mut ctx, "app", &log)
            .unwrap_or_else(|e| panic!("mode {mode}: {e:#}"));
        assert!(pushed, "mode {mode}");
        assert_every_request_reached_the_forge(&forge, &hook_log, mode);
    }
}
