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
        .or_else(|| configured(env.var("ANODIZER_GITHUB_API_BASE").as_deref()))
        .unwrap_or_else(|| GITHUB_API.to_string())
}

/// The REST API base of the public indexes anodizer opens pull requests
/// against (homebrew-core, krew-index, winget-pkgs, SchemaStore). They live
/// on github.com whatever host `github_urls` names, so the config is not
/// read; the `ANODIZER_GITHUB_API_BASE` test hook still is.
pub fn public_index_api_base<E: crate::EnvSource + ?Sized>(env: &E) -> String {
    api_base(None, env)
}

/// The upload base for release assets: `github_urls.upload`, else
/// [`GITHUB_UPLOADS`], with any trailing `/` taken off.
pub fn upload_base(urls: Option<&GitHubUrlsConfig>) -> String {
    configured(urls.and_then(|u| u.upload.as_deref())).unwrap_or_else(|| GITHUB_UPLOADS.to_string())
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

/// Whether `url` is a github.com address (`github.com` or one of its
/// subdomains), by its host.
pub fn is_github_com(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let host = rest
        .split(['/', '?', '#', ':'])
        .next()
        .unwrap_or("")
        .rsplit('@')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    host == GITHUB_HOST || host.ends_with(".github.com")
}

#[cfg(test)]
mod tests;
