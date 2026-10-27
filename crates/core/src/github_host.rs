//! The GitHub host a run talks to, read from `github_urls`.
//!
//! Every GitHub address anodizer builds (an API request, a release page, a
//! clone URL, a pull request listing) starts from one of the bases here, so a
//! GitHub Enterprise Server config (`github_urls.api`, `github_urls.download`)
//! points every caller at the same host. The literal github.com spellings live
//! only in this module.
//!
//! ```
//! use anodizer_core::config::GitHubUrlsConfig;
//! use anodizer_core::github_host::{api_base, web_base};
//!
//! let ghes = GitHubUrlsConfig {
//!     api: Some("https://ghe.example.com/api/v3/".into()),
//!     ..Default::default()
//! };
//! let env = anodizer_core::MapEnvSource::new();
//! assert_eq!(api_base(Some(&ghes), &env), "https://ghe.example.com/api/v3");
//! assert_eq!(web_base(Some(&ghes)), "https://ghe.example.com");
//! assert_eq!(web_base(None), "https://github.com");
//! ```

use crate::config::GitHubUrlsConfig;

/// The REST API base of github.com.
pub const GITHUB_API: &str = "https://api.github.com";
/// The web base of github.com: release pages, clone URLs, profiles.
pub const GITHUB_WEB: &str = "https://github.com";
/// The release-asset upload base of github.com.
pub const GITHUB_UPLOADS: &str = "https://uploads.github.com";
/// The raw file content base of github.com: a public index's files and the
/// `owner/repo/ref/path` include shorthand, which name github.com whatever
/// host the run's `github_urls` names.
pub const GITHUB_RAW: &str = "https://raw.githubusercontent.com";
/// The host name of github.com, as `gh` names it.
pub const GITHUB_HOST: &str = "github.com";

fn configured(value: Option<&str>) -> Option<String> {
    value
        .map(|v| v.trim().trim_end_matches('/'))
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

/// The REST API base: `github_urls.api`, else the `ANODIZER_GITHUB_API_BASE`
/// test hook, else [`GITHUB_API`], with any trailing `/` taken off.
pub fn api_base<E: crate::EnvSource + ?Sized>(urls: Option<&GitHubUrlsConfig>, env: &E) -> String {
    configured(urls.and_then(|u| u.api.as_deref()))
        .or_else(|| test_hook(env))
        .unwrap_or_else(|| GITHUB_API.to_string())
}

/// The `ANODIZER_GITHUB_API_BASE` test hook, which points every GitHub call
/// of a test at a loopback server. It is read only in a build with the
/// `test-helpers` feature, so an exported variable cannot send a production
/// run's API calls and uploads to another host.
#[cfg(feature = "test-helpers")]
fn test_hook<E: crate::EnvSource + ?Sized>(env: &E) -> Option<String> {
    configured(env.var("ANODIZER_GITHUB_API_BASE").as_deref())
}

#[cfg(not(feature = "test-helpers"))]
fn test_hook<E: crate::EnvSource + ?Sized>(_env: &E) -> Option<String> {
    None
}

/// The REST API base of the public indexes anodizer opens pull requests
/// against (homebrew-core, krew-index, winget-pkgs, SchemaStore). They live
/// on github.com whatever host `github_urls` names, so the config is not
/// read; the `ANODIZER_GITHUB_API_BASE` test hook still is.
pub fn public_index_api_base<E: crate::EnvSource + ?Sized>(env: &E) -> String {
    api_base(None, env)
}

/// The upload base for release assets: `github_urls.upload`, else the
/// `ANODIZER_GITHUB_API_BASE` test hook (one loopback server answers both),
/// else [`GITHUB_UPLOADS`], with any trailing `/` taken off.
pub fn upload_base<E: crate::EnvSource + ?Sized>(
    urls: Option<&GitHubUrlsConfig>,
    env: &E,
) -> String {
    configured(urls.and_then(|u| u.upload.as_deref()))
        .or_else(|| test_hook(env))
        .unwrap_or_else(|| GITHUB_UPLOADS.to_string())
}

/// The web base repositories, release pages and clone URLs sit under:
/// `github_urls.download`, else the host `github_urls.api` names (with the
/// API's scheme; `api.github.com` is github.com and `api.<tenant>.ghe.com`
/// is `<tenant>.ghe.com`), else [`GITHUB_WEB`].
pub fn web_base(urls: Option<&GitHubUrlsConfig>) -> String {
    if let Some(download) = configured(urls.and_then(|u| u.download.as_deref())) {
        return download;
    }
    let Some(api) = configured(urls.and_then(|u| u.api.as_deref())) else {
        return GITHUB_WEB.to_string();
    };
    let scheme = api.split_once("://").map_or("https", |(s, _)| s);
    match crate::git::gh_host_for_api(&api) {
        Some(host) if host == GITHUB_HOST => GITHUB_WEB.to_string(),
        Some(host) => format!("{scheme}://{host}"),
        None => GITHUB_WEB.to_string(),
    }
}

/// The web page of `owner/name`.
pub fn repo_url(urls: Option<&GitHubUrlsConfig>, owner: &str, name: &str) -> String {
    format!("{}/{owner}/{name}", web_base(urls))
}

/// The https clone URL of `owner/name`.
pub fn clone_url(urls: Option<&GitHubUrlsConfig>, owner: &str, name: &str) -> String {
    format!("{}.git", repo_url(urls, owner, name))
}

/// `url` parsed as a URL, read as `https://<url>` when it names no scheme
/// (a bare host, `host:port`, `user@host/path`). The host comes back
/// lowercased, without userinfo; the port is the one written, if any.
pub(crate) fn parse_address(url: &str) -> Option<reqwest::Url> {
    let url = url.trim();
    // `https:///x` parses as host `x` under the WHATWG rules reqwest follows;
    // an address that writes no authority names no host.
    if url
        .split_once("://")
        .is_some_and(|(_, rest)| rest.starts_with('/'))
    {
        return None;
    }
    let parsed = if url.contains("://") {
        reqwest::Url::parse(url)
    } else {
        reqwest::Url::parse(&format!("https://{url}"))
    };
    parsed
        .ok()
        .filter(|u| u.host_str().is_some_and(|h| !h.is_empty()))
}

/// Whether `url` is a github.com address (`github.com` or one of its
/// subdomains), by its host: a userinfo, a port, the case and a trailing
/// dot do not change the answer.
pub fn is_github_com(url: &str) -> bool {
    let Some(parsed) = parse_address(url) else {
        return false;
    };
    let host = parsed.host_str().unwrap_or_default();
    let host = host.strip_suffix('.').unwrap_or(host);
    host == GITHUB_HOST || host.ends_with(".github.com")
}

#[cfg(test)]
mod tests;
