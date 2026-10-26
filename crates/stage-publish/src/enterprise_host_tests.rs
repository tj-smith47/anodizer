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
