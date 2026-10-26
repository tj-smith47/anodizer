//! A context whose `github_urls.api` names a GitHub Enterprise host, in each
//! config mode, for the tests that hold where a publisher's GitHub API calls
//! go.

use anodizer_core::MapEnvSource;
use anodizer_core::config::{CrateConfig, GitHubUrlsConfig};
use anodizer_core::context::{Context, ContextOptions};
use anodizer_core::test_helpers::tag_families::{
    scope_mode_config, scope_mode_ctx, two_family_repo,
};

/// The API base the config names.
pub(crate) const ENTERPRISE_API: &str = "https://ghe.example.com/api/v3";

/// The API base `ANODIZER_GITHUB_API_BASE` names in the same run; the config
/// outranks it, and a public index on github.com reads it.
pub(crate) const ENV_API: &str = "https://env.example.com/api";

/// A context in `mode` with every crate built through `with`, whose config
/// names [`ENTERPRISE_API`] and whose environment names [`ENV_API`].
pub(crate) fn enterprise_ctx(
    mode: &str,
    with: impl Fn(&mut CrateConfig),
) -> (tempfile::TempDir, Context) {
    let repo = two_family_repo();
    let mut config = scope_mode_config(mode, with);
    config.github_urls = Some(GitHubUrlsConfig {
        api: Some(ENTERPRISE_API.to_string()),
        ..Default::default()
    });
    let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
    ctx.set_env_source(MapEnvSource::new().with("ANODIZER_GITHUB_API_BASE", ENV_API));
    (repo, ctx)
}

#[cfg(unix)]
/// The answers a forge gives a publisher's pull request flow: no open pull
/// request, `main` as every repository's default branch, and a created one.
pub(crate) fn pull_request_routes(method: &str, path: &str) -> Option<(u16, String)> {
    let route = path.split('?').next().unwrap_or(path);
    match method {
        "GET" if route.ends_with("/pulls") => Some((200, "[]".to_string())),
        "GET" if route.starts_with("/api/v3/repos/") && route.matches('/').count() == 5 => {
            Some((200, r#"{"default_branch":"main"}"#.to_string()))
        }
        "POST" if route.ends_with("/pulls") => Some((
            201,
            r#"{"number":1,"html_url":"http://forge.invalid/pull/1"}"#.to_string(),
        )),
        _ => None,
    }
}

#[cfg(unix)]
/// A context in `mode` whose `github_urls` name `forge` (the API and the
/// web base) and whose `ANODIZER_GITHUB_API_BASE` names `hook`, a second
/// loopback host no request may reach. Each crate is built through `with`
/// and given an archive per Linux, macOS and Windows target.
pub(crate) fn forge_ctx(
    mode: &str,
    forge: &anodizer_core::test_helpers::git_forge::GitForge,
    hook: std::net::SocketAddr,
    with: impl Fn(&mut CrateConfig),
) -> (tempfile::TempDir, Context) {
    let repo = two_family_repo();
    let mut config = scope_mode_config(mode, with);
    config.github_urls = Some(GitHubUrlsConfig {
        api: Some(forge.api_base()),
        download: Some(forge.web_base()),
        ..Default::default()
    });
    let names: Vec<String> = config.crates.iter().map(|c| c.name.clone()).collect();
    let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
    ctx.set_env_source(
        MapEnvSource::new().with("ANODIZER_GITHUB_API_BASE", format!("http://{hook}")),
    );
    for name in &names {
        for (target, file) in [
            ("x86_64-unknown-linux-gnu", "linux-amd64.tar.gz"),
            ("aarch64-apple-darwin", "darwin-arm64.tar.gz"),
            ("x86_64-pc-windows-msvc", "windows-amd64.zip"),
        ] {
            let file = format!("{name}-{file}");
            let mut metadata = std::collections::HashMap::new();
            metadata.insert(
                "url".to_string(),
                format!("https://downloads.example/{file}"),
            );
            metadata.insert("sha256".to_string(), "d".repeat(64));
            metadata.insert(
                "format".to_string(),
                file.rsplit_once('.')
                    .map_or("zip", |(_, f)| f)
                    .replace("gz", "tar.gz"),
            );
            ctx.artifacts.add(anodizer_core::artifact::Artifact {
                kind: anodizer_core::artifact::ArtifactKind::Archive,
                path: std::path::PathBuf::from(format!("dist/{file}")),
                name: file.clone(),
                target: Some(target.to_string()),
                crate_name: name.clone(),
                metadata,
                size: None,
            });
        }
    }
    (repo, ctx)
}

#[cfg(unix)]
/// Every request of the run reached `forge`, naming its host, and none
/// reached `hook`; the run cloned, pushed and opened its pull request there.
pub(crate) fn assert_every_request_reached_the_forge(
    forge: &anodizer_core::test_helpers::git_forge::GitForge,
    hook: &std::sync::Mutex<Vec<anodizer_core::test_helpers::scripted_responder::RequestLog>>,
    label: &str,
) {
    let hook = hook.lock().unwrap();
    assert!(
        hook.is_empty(),
        "{label}: requests left the configured host: {:?}",
        hook.iter()
            .map(|r| format!("{} {}", r.method, r.path))
            .collect::<Vec<_>>()
    );
    let requests = forge.requests();
    let host = forge.host();
    for r in &requests {
        assert_eq!(
            r.header("host"),
            Some(host.as_str()),
            "{label}: {} {}",
            r.method,
            r.path
        );
    }
    let seen =
        |pred: &dyn Fn(&anodizer_core::test_helpers::scripted_responder::RequestLog) -> bool| {
            requests.iter().any(pred)
        };
    let all: Vec<String> = requests
        .iter()
        .map(|r| format!("{} {}", r.method, r.path))
        .collect();
    assert!(
        seen(&|r| r.path.contains("service=git-upload-pack")),
        "{label}: no clone: {all:#?}"
    );
    assert!(
        seen(&|r| r.method == "POST" && r.path.ends_with("/git-receive-pack")),
        "{label}: no push: {all:#?}"
    );
    assert!(
        seen(&|r| r.method == "POST"
            && r.path.starts_with("/api/v3/")
            && r.path.ends_with("/pulls")),
        "{label}: no pull request: {all:#?}"
    );
}
