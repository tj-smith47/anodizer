use anodizer_core::Publisher;
use anodizer_core::config::{GitLabUrlsConfig, GiteaUrlsConfig, ReleaseConfig, ScmRepoConfig};
use anodizer_core::context::Context;
use anodizer_core::log::{LogCapture, LogLevel};
use anodizer_core::publish_evidence::GithubReleaseExtra;
use anodizer_core::scm::ScmTokenType;
use anodizer_core::test_helpers::TestContextBuilder;
use anodizer_core::test_helpers::scripted_responder::{
    RequestLog, ScriptedRoute, spawn_scripted_responder,
};
use anodizer_core::{PublishEvidence, PublishEvidenceExtra};

use crate::publisher::{GithubReleasePublisher, GithubReleaseTarget};

const NO_CONTENT: &str = "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n";
const NOT_FOUND: &str =
    "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}";
const LISTS_ANOTHER: &str = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 25\r\n\r\n[{\"tag_name\":\"v0.9.0\"}]  ";
const LISTS_IT: &str = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 25\r\n\r\n[{\"tag_name\":\"v1.0.0\"}]  ";
const LISTING_FAILS: &str = "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\n\r\nboom";

/// The paths one forge's delete and listing take for `acme/widget` at
/// `v1.0.0`, and the header its token rides in.
struct ForgeShape {
    forge: ScmTokenType,
    delete: &'static str,
    list: &'static str,
    auth: (&'static str, &'static str),
    page: &'static str,
}

const FORGES: [ForgeShape; 2] = [
    ForgeShape {
        forge: ScmTokenType::GitLab,
        delete: "/api/v4/projects/acme%2Fwidget/releases/v1.0.0",
        list: "/api/v4/projects/acme%2Fwidget/releases?per_page=50&page=1",
        auth: ("PRIVATE-TOKEN", "forge-token"),
        page: "https://gitlab.example.com/acme/widget/-/releases/v1.0.0",
    },
    ForgeShape {
        forge: ScmTokenType::Gitea,
        delete: "/api/v1/repos/acme/widget/releases/tags/v1.0.0",
        list: "/api/v1/repos/acme/widget/releases?limit=50&page=1",
        auth: ("Authorization", "token forge-token"),
        page: "https://gitea.example.com/acme/widget/releases/tag/v1.0.0",
    },
];

fn route(method: &'static str, path: &'static str, response: &'static str) -> ScriptedRoute {
    ScriptedRoute {
        method,
        path_pattern: path,
        response,
        times: None,
    }
}

fn target(forge: ScmTokenType, crate_name: &str, tag: &str) -> GithubReleaseTarget {
    GithubReleaseTarget {
        forge: Some(forge),
        crate_name: crate_name.into(),
        owner: "acme".into(),
        repo: "widget".into(),
        tag: tag.into(),
        ..GithubReleaseTarget::default()
    }
}

fn evidence(targets: Vec<GithubReleaseTarget>) -> PublishEvidence {
    let mut evidence = PublishEvidence::new(GithubReleasePublisher::PUBLISHER_NAME);
    evidence.extra = PublishEvidenceExtra::GithubRelease(GithubReleaseExtra {
        github_release_targets: targets,
    });
    evidence
}

/// Point `ctx` at a forge API on `base`, with the run token `token`.
fn on_forge(ctx: &mut Context, forge: ScmTokenType, base: &str, token: Option<&str>) {
    ctx.token_type = forge;
    ctx.options.token = token.map(str::to_string);
    match forge {
        ScmTokenType::GitLab => {
            ctx.config.gitlab_urls = Some(GitLabUrlsConfig {
                api: Some(format!("{base}/api/v4")),
                download: Some("https://gitlab.example.com".into()),
                ..Default::default()
            })
        }
        ScmTokenType::Gitea => {
            ctx.config.gitea_urls = Some(GiteaUrlsConfig {
                api: Some(base.to_string()),
                download: Some("https://gitea.example.com".into()),
                ..Default::default()
            })
        }
        ScmTokenType::GitHub => unreachable!("a GitHub release is withdrawn through gh"),
    }
}

/// Roll back one `v1.0.0` release of `acme/widget` on `shape`'s forge,
/// served by `routes`, and return the result, every request and every
/// status and warn line.
fn roll_back(
    shape: &ForgeShape,
    routes: Vec<ScriptedRoute>,
) -> (
    anyhow::Result<()>,
    Vec<RequestLog>,
    Vec<String>,
    Vec<String>,
) {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, requests) = spawn_scripted_responder(routes);
    let mut ctx = TestContextBuilder::new().build();
    on_forge(
        &mut ctx,
        shape.forge,
        &format!("http://{addr}"),
        Some("forge-token"),
    );
    let capture = LogCapture::new();
    ctx.with_log_capture(capture.clone());
    let result = GithubReleasePublisher::default().rollback(
        &mut ctx,
        &evidence(vec![target(shape.forge, "demo", "v1.0.0")]),
    );
    let requests = requests.lock().unwrap().clone();
    (
        result,
        requests,
        capture.printed_messages(LogLevel::Status),
        capture.printed_messages(LogLevel::Warn),
    )
}

/// A GitLab or Gitea release the run recorded is deleted through the
/// forge's own API with the forge's token header; a 404 is an absence only
/// when the same token lists the releases without the tag, a listing that
/// still holds it leaves the release in place, and a listing that fails
/// leaves its absence unproven.
#[test]
fn a_forge_release_is_deleted_and_a_404_is_absent_only_when_the_listing_agrees() {
    for shape in &FORGES {
        let name = shape.forge.name();

        let (result, requests, status, _) =
            roll_back(shape, vec![route("DELETE", shape.delete, NO_CONTENT)]);
        result.unwrap_or_else(|e| panic!("{name}: {e:#}"));
        assert_eq!(requests.len(), 1, "{name}: {requests:?}");
        assert_eq!(requests[0].method, "DELETE", "{name}");
        assert_eq!(requests[0].path, shape.delete, "{name}");
        assert_eq!(
            requests[0].header(shape.auth.0),
            Some(shape.auth.1),
            "{name}"
        );
        assert!(
            status.contains(&format!("deleted {name} release v1.0.0 from acme/widget")),
            "{name}: {status:?}"
        );

        let (result, requests, status, _) = roll_back(
            shape,
            vec![
                route("DELETE", shape.delete, NOT_FOUND),
                route("GET", shape.list, LISTS_ANOTHER),
            ],
        );
        result.unwrap_or_else(|e| panic!("{name}: {e:#}"));
        assert_eq!(requests.len(), 2, "{name}: {requests:?}");
        assert!(
            status.contains(&format!(
                "{name} release v1.0.0 on acme/widget already absent"
            )),
            "{name}: {status:?}"
        );

        let (result, _, _, warns) = roll_back(
            shape,
            vec![
                route("DELETE", shape.delete, NOT_FOUND),
                route("GET", shape.list, LISTS_IT),
            ],
        );
        let err = format!("{:#}", result.expect_err("a release still listed stays"));
        assert!(
            err.starts_with(
                "github-release rollback left 1 target in place: release v1.0.0 on acme/widget"
            ),
            "{name}: {err}"
        );
        assert_eq!(
            warns,
            [format!(
                "{name} release delete failed for v1.0.0 on acme/widget: the release delete \
                 answered HTTP 404: {{}}, yet the releases of acme/widget still list it; \
                 manual cleanup required at {}",
                shape.page
            )],
            "{name}"
        );

        let (result, _, _, warns) = roll_back(
            shape,
            vec![
                route("DELETE", shape.delete, NOT_FOUND),
                route("GET", shape.list, LISTING_FAILS),
            ],
        );
        let err = format!("{:#}", result.expect_err("an unproven absence stays"));
        assert!(
            err.contains("release v1.0.0 on acme/widget"),
            "{name}: {err}"
        );
        assert_eq!(warns.len(), 1, "{name}: {warns:?}");
        assert!(
            warns[0].contains("listing the releases of acme/widget answered: HTTP 500: boom"),
            "{name}: {warns:?}"
        );
    }
}

/// A forge that refuses the connection, and a run with no forge token,
/// leave the release in place and name the page to clean it up by hand.
#[test]
fn a_forge_release_that_cannot_be_reached_or_has_no_token_stays_and_names_its_page() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    for shape in &FORGES {
        let name = shape.forge.name();
        for token in [Some("forge-token"), None] {
            let mut ctx = TestContextBuilder::new().build();
            let addr = anodizer_core::test_helpers::refusing_addr::refusing_addr();
            on_forge(&mut ctx, shape.forge, &format!("http://{addr}"), token);
            let capture = LogCapture::new();
            ctx.with_log_capture(capture.clone());
            let result = GithubReleasePublisher::default().rollback(
                &mut ctx,
                &evidence(vec![target(shape.forge, "demo", "v1.0.0")]),
            );
            let err = format!("{:#}", result.expect_err("the release stays"));
            assert!(
                err.contains("release v1.0.0 on acme/widget"),
                "{name}: {err}"
            );
            let warns = capture.printed_messages(LogLevel::Warn);
            assert_eq!(warns.len(), 1, "{name} {token:?}: {warns:?}");
            assert!(
                warns[0].ends_with(&format!("; manual cleanup required at {}", shape.page)),
                "{name} {token:?}: {warns:?}"
            );
            let cause = match token {
                Some(_) => "the release delete failed: ",
                None => "no ",
            };
            assert!(
                warns[0].contains(&format!(
                    "{name} release delete failed for v1.0.0 on acme/widget: {cause}"
                )),
                "{name} {token:?}: {warns:?}"
            );
        }
    }
}

/// Each crate's release is deleted with the token its own release block
/// names, in a single crate, a lockstep pair sharing one release and
/// crates tagging separately.
#[test]
fn each_crates_forge_release_is_deleted_with_its_own_token_in_every_config_mode() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use anodizer_core::test_helpers::tag_families::{SCOPE_MODES, scope_mode_config};
    for shape in &FORGES {
        let name = shape.forge.name();
        for mode in SCOPE_MODES {
            let forge = shape.forge;
            let config = scope_mode_config(mode, |c| {
                let repo = ScmRepoConfig {
                    owner: "acme".into(),
                    name: "widget".into(),
                    // The version renders in the crate's scope at the tag the
                    // release recorded, as it did for the release.
                    token: Some(format!("token-{}-{{{{ .Version }}}}", c.name)),
                };
                c.release = Some(match forge {
                    ScmTokenType::GitLab => ReleaseConfig {
                        gitlab: Some(repo),
                        ..Default::default()
                    },
                    _ => ReleaseConfig {
                        gitea: Some(repo),
                        ..Default::default()
                    },
                });
            });
            let (targets, routes): (Vec<_>, Vec<_>) = match mode {
                "single" => (vec![target(forge, "app", "v1.0.0")], vec![shape.delete]),
                "lockstep" => (vec![target(forge, "core", "v1.0.0")], vec![shape.delete]),
                _ => {
                    let other: &'static str = Box::leak(
                        shape
                            .delete
                            .replace("v1.0.0", "app-v2.0.0")
                            .into_boxed_str(),
                    );
                    let core: &'static str = Box::leak(
                        shape
                            .delete
                            .replace("v1.0.0", "core-v1.0.0")
                            .into_boxed_str(),
                    );
                    (
                        vec![
                            target(forge, "core", "core-v1.0.0"),
                            target(forge, "app", "app-v2.0.0"),
                        ],
                        vec![core, other],
                    )
                }
            };
            let (addr, requests) = spawn_scripted_responder(
                routes
                    .iter()
                    .map(|path| route("DELETE", path, NO_CONTENT))
                    .collect(),
            );
            let mut ctx = TestContextBuilder::new().crates(config.crates).build();
            on_forge(
                &mut ctx,
                forge,
                &format!("http://{addr}"),
                Some("run-token"),
            );
            GithubReleasePublisher::default()
                .rollback(&mut ctx, &evidence(targets.clone()))
                .unwrap_or_else(|e| panic!("{name} {mode}: {e:#}"));
            let requests = requests.lock().unwrap().clone();
            assert_eq!(requests.len(), targets.len(), "{name} {mode}: {requests:?}");
            for (request, target) in requests.iter().zip(&targets) {
                let version = target.tag.rsplit('v').next().unwrap();
                let token = format!("token-{}-{version}", target.crate_name);
                let expected = match forge {
                    ScmTokenType::GitLab => token,
                    _ => format!("token {token}"),
                };
                assert_eq!(
                    request.header(shape.auth.0),
                    Some(expected.as_str()),
                    "{name} {mode} {}",
                    target.tag
                );
            }
        }
    }
}
