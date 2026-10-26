//! The GitHub release rollback gate accepts every credential the rollback
//! reads, in a single crate, a lockstep workspace and per-crate tags: the
//! crate's own `release.github.token`, a sibling crate's token for the same
//! repository, the run token, the GitHub variables, gh's own variables for
//! the host (the Enterprise pair on an Enterprise host) and gh's stored
//! login. With none of them the gate names the label.

use super::{GithubReleaseTarget, missing_for_config, missing_for_record};
use anodizer_core::MapEnvSource;
use anodizer_core::config::{GitHubUrlsConfig, ReleaseConfig, ScmRepoConfig};
use anodizer_core::context::{Context, ContextOptions};
use anodizer_core::git::GhCli;
use anodizer_core::scm::ScmTokenType;
use anodizer_core::test_helpers::fake_tool::FakeToolDir;
use anodizer_core::test_helpers::tag_families::{
    SCOPE_MODES, scope_mode_config, scope_mode_ctx, two_family_repo,
};

const LABEL: &str = "GITHUB_TOKEN contents:write";

#[derive(Clone, Copy, Debug)]
enum Source {
    Env(&'static str),
    RunToken,
    OwnToken,
    SiblingToken,
    GhLogin,
}

struct Setup {
    source: Option<Source>,
    enterprise: bool,
}

fn ctx_for(repo: &std::path::Path, mode: &str, setup: &Setup) -> Context {
    let source = setup.source;
    let config = scope_mode_config(mode, |c| {
        let token = match source {
            Some(Source::OwnToken) if c.name == "app" => Some("own-token".to_string()),
            Some(Source::SiblingToken) if c.name == "core" => Some("sibling-token".to_string()),
            _ => None,
        };
        c.release = Some(ReleaseConfig {
            github: Some(ScmRepoConfig {
                owner: "acme".to_string(),
                name: "widget".to_string(),
                token,
            }),
            ..Default::default()
        });
    });
    let options = ContextOptions {
        token: matches!(source, Some(Source::RunToken)).then(|| "run-token".to_string()),
        ..Default::default()
    };
    let mut ctx = scope_mode_ctx(repo, config, options);
    if setup.enterprise {
        ctx.config.github_urls = Some(GitHubUrlsConfig {
            api: Some("https://ghe.example.com/api/v3/".to_string()),
            ..Default::default()
        });
    }
    let mut env = MapEnvSource::new();
    if let Some(Source::Env(var)) = source {
        env = env.with(var, "secret-value");
    }
    ctx.set_env_source(env);
    ctx
}

/// A gh that holds a login when `logged_in`, else one that refuses
/// `gh auth token` the way gh does with no login.
fn gh_stub(tools: &FakeToolDir, ctx: &Context, logged_in: bool) -> GhCli {
    if logged_in {
        tools.tool("gh").stdout("gho_stored_login\n").install();
    } else {
        tools
            .tool("gh")
            .stderr("no oauth token found\n")
            .exit(1)
            .install();
    }
    GhCli::for_urls(&tools.tool_path("gh"), ctx.config.github_urls.as_ref())
}

fn config_gate(ctx: &Context, logged_in: bool) -> Option<&'static str> {
    let tools = FakeToolDir::new();
    let gh = gh_stub(&tools, ctx, logged_in);
    missing_for_config(ctx, LABEL, gh)
}

#[test]
fn the_release_rollback_gate_accepts_every_source_the_rollback_reads_in_every_config_mode() {
    let repo = two_family_repo();
    let public = [
        Source::OwnToken,
        Source::SiblingToken,
        Source::RunToken,
        Source::Env("ANODIZER_GITHUB_TOKEN"),
        Source::Env("GITHUB_TOKEN"),
        Source::Env("GH_TOKEN"),
        Source::GhLogin,
    ];
    let enterprise = [
        Source::OwnToken,
        Source::RunToken,
        Source::Env("ANODIZER_GITHUB_TOKEN"),
        Source::Env("GH_ENTERPRISE_TOKEN"),
        Source::Env("GITHUB_ENTERPRISE_TOKEN"),
        Source::GhLogin,
    ];
    for mode in SCOPE_MODES {
        for (is_enterprise, sources) in [(false, &public[..]), (true, &enterprise[..])] {
            let bare = ctx_for(
                repo.path(),
                mode,
                &Setup {
                    source: None,
                    enterprise: is_enterprise,
                },
            );
            assert_eq!(
                config_gate(&bare, false),
                Some(LABEL),
                "{mode} (enterprise {is_enterprise}): no credential, yet the gate passed"
            );
            for source in sources {
                if matches!(source, Source::SiblingToken) && mode == "single" {
                    continue;
                }
                let ctx = ctx_for(
                    repo.path(),
                    mode,
                    &Setup {
                        source: Some(*source),
                        enterprise: is_enterprise,
                    },
                );
                let logged_in = matches!(source, Source::GhLogin);
                assert_eq!(
                    config_gate(&ctx, logged_in),
                    None,
                    "{mode} (enterprise {is_enterprise}): {source:?} is read by the rollback but not by its gate"
                );
            }
        }
    }
}

/// gh reads `GH_ENTERPRISE_TOKEN` only for an Enterprise host, so on
/// github.com it is no credential for the rollback, and `GH_TOKEN` is none
/// for an Enterprise host.
#[test]
fn a_gh_variable_counts_only_for_the_host_gh_reads_it_for() {
    let repo = two_family_repo();
    for (enterprise, var) in [(false, "GH_ENTERPRISE_TOKEN"), (true, "GITHUB_TOKEN")] {
        let ctx = ctx_for(
            repo.path(),
            "single",
            &Setup {
                source: Some(Source::Env(var)),
                enterprise,
            },
        );
        // `GITHUB_TOKEN` is also the run token's variable, which the
        // release reads whatever the host.
        let expected = (var != "GITHUB_TOKEN").then_some(LABEL);
        assert_eq!(
            config_gate(&ctx, false),
            expected,
            "{var}, enterprise {enterprise}"
        );
    }
}

#[test]
fn a_recorded_release_is_reachable_when_any_target_has_a_credential() {
    let repo = two_family_repo();
    let target = |forge: Option<ScmTokenType>| GithubReleaseTarget {
        crate_name: "app".to_string(),
        owner: "acme".to_string(),
        repo: "widget".to_string(),
        tag: "v1.0.0".to_string(),
        forge,
        ..Default::default()
    };
    for mode in SCOPE_MODES {
        let mut bare = ctx_for(
            repo.path(),
            mode,
            &Setup {
                source: None,
                enterprise: false,
            },
        );
        let tools = FakeToolDir::new();
        let refusing = gh_stub(&tools, &bare, false);
        assert_eq!(
            missing_for_record(&mut bare, LABEL, &[target(None)], refusing.clone()),
            Some(LABEL),
            "{mode}"
        );
        assert_eq!(
            missing_for_record(&mut bare, LABEL, &[], refusing.clone()),
            None,
            "{mode}: an empty record has nothing to roll back"
        );
        // A GitLab release is deleted through GitLab's API, never gh: gh's
        // login reaches it no more than a GitHub token does.
        let logged_tools = FakeToolDir::new();
        let logged_in = gh_stub(&logged_tools, &bare, true);
        assert_eq!(
            missing_for_record(
                &mut bare,
                LABEL,
                &[target(Some(ScmTokenType::GitLab))],
                logged_in
            ),
            Some(LABEL),
            "{mode}: a gh login reached a GitLab release"
        );
        let mut gitlab = ctx_for(
            repo.path(),
            mode,
            &Setup {
                source: None,
                enterprise: false,
            },
        );
        gitlab.token_type = ScmTokenType::GitLab;
        gitlab.options.token = Some("glpat-run".to_string());
        assert_eq!(
            missing_for_record(
                &mut gitlab,
                LABEL,
                &[target(Some(ScmTokenType::GitLab)), target(None)],
                refusing,
            ),
            None,
            "{mode}: the GitLab run token reaches the GitLab release"
        );
    }
}
