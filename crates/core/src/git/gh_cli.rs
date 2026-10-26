//! The `gh` program a GitHub call runs, the host it talks to and the token
//! it sends.
//!
//! gh talks to the host `GH_HOST` names, else the one host it is logged in
//! to, else github.com, and reads its token from a variable that depends on
//! that host (go-gh `auth.TokenForHost`): `GH_TOKEN`, then `GITHUB_TOKEN`
//! for github.com, a `*.ghe.com` tenancy and `github.localhost`, and
//! `GH_ENTERPRISE_TOKEN`, then `GITHUB_ENTERPRISE_TOKEN` for any other host
//! (a GitHub Enterprise Server). A call for a release on an Enterprise
//! Server therefore names the host and hands the token in the host's own
//! variable.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The gh a call runs: the program, and the host and token it is given.
///
/// A bare [`Path`] is a gh that keeps the host and the token it reads
/// itself; a [`GhCli`] names them.
pub trait GhProgram {
    /// The program to run (`gh`, a path to a stub in a test).
    fn program(&self) -> &Path;
    /// The host gh is pointed at through `GH_HOST`, `None` to leave gh's
    /// own choice.
    fn host(&self) -> Option<&str> {
        None
    }
    /// The token gh is handed in the host's token variable, `None` to let
    /// gh read its own.
    fn token(&self) -> Option<&str> {
        None
    }
}

impl GhProgram for Path {
    fn program(&self) -> &Path {
        self
    }
}

impl GhProgram for PathBuf {
    fn program(&self) -> &Path {
        self
    }
}

/// A gh pointed at one GitHub host, with the token for the repository it
/// works on.
#[derive(Clone, PartialEq, Eq)]
pub struct GhCli {
    program: PathBuf,
    host: String,
    web: String,
    token: Option<String>,
}

crate::redact::debug_redacted!(GhCli { program, host, web } redact { token });

impl GhCli {
    /// gh from `PATH` for the host `api` names (`github_urls.api`; unset is
    /// github.com).
    pub fn for_api(api: Option<&str>) -> Self {
        Self::with_program(Path::new("gh"), api)
    }

    /// `program` as the gh for the host `api` names. The API base is read
    /// through [`crate::github_host::api_base`], so with no `api` the
    /// `ANODIZER_GITHUB_API_BASE` test hook points gh where it points every
    /// other GitHub call.
    pub fn with_program(program: &Path, api: Option<&str>) -> Self {
        let urls = crate::config::GitHubUrlsConfig {
            api: api.map(str::to_string),
            ..Default::default()
        };
        let resolved = crate::github_host::api_base(Some(&urls), &crate::ProcessEnvSource);
        let host = gh_host_for_api(&resolved)
            .unwrap_or_else(|| crate::github_host::GITHUB_HOST.to_string());
        Self {
            program: program.to_path_buf(),
            web: crate::github_host::web_base(Some(&urls)),
            host,
            token: None,
        }
    }

    /// `program` as the gh for the repository host `urls` names
    /// (`github_urls`): the host of its `api`, and its `download` as the
    /// base of a release page (else `https://<host>`).
    pub fn for_urls(program: &Path, urls: Option<&crate::config::GitHubUrlsConfig>) -> Self {
        let mut gh = Self::with_program(program, urls.and_then(|u| u.api.as_deref()));
        gh.web = crate::github_host::web_base(urls);
        gh
    }

    /// The same gh, handed `token` (a blank one is no token).
    #[must_use]
    pub fn with_token(mut self, token: Option<&str>) -> Self {
        self.token = token.and_then(super::non_blank_token);
        self
    }

    /// The host gh talks to (`github.com`, `ghe.example.com`).
    pub fn host_name(&self) -> &str {
        &self.host
    }

    /// The web page of the release at `tag` on `owner/repo`.
    pub fn release_page(&self, owner: &str, repo: &str, tag: &str) -> String {
        format!("{}/{owner}/{repo}/releases/tag/{tag}", self.web)
    }
}

impl GhProgram for GhCli {
    fn program(&self) -> &Path {
        &self.program
    }
    fn host(&self) -> Option<&str> {
        Some(&self.host)
    }
    fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }
}

/// The host gh names for the API base `api`: `https://api.github.com` is
/// `github.com`, `https://api.acme.ghe.com` is `acme.ghe.com`, and an
/// Enterprise Server base (`https://ghe.example.com/api/v3`) is its host,
/// with its port when it names one. `None` for a base with no host.
pub fn gh_host_for_api(api: &str) -> Option<String> {
    let parsed = crate::github_host::parse_address(api)?;
    let host = parsed.host_str()?;
    let host = host.strip_suffix('.').unwrap_or(host);
    if crate::github_host::is_github_com(host) {
        return Some(crate::github_host::GITHUB_HOST.to_string());
    }
    if let Some(tenant) = host.strip_prefix("api.")
        && tenant.ends_with(".ghe.com")
    {
        return Some(tenant.to_string());
    }
    Some(match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    })
}

/// Whether gh reads the enterprise variables for `host`: any host but
/// github.com, `github.localhost` and a `*.ghe.com` tenancy, read by its
/// host whatever its case or port.
pub fn gh_host_is_enterprise(host: &str) -> bool {
    let Some(parsed) = crate::github_host::parse_address(host) else {
        return true;
    };
    let host = parsed.host_str().unwrap_or_default();
    !(host == crate::github_host::GITHUB_HOST
        || host == "github.localhost"
        || host.ends_with(".ghe.com"))
}

/// The variables gh reads its token from for `host`, in its order; `None`
/// is the host gh picks itself, read as github.com.
pub fn gh_token_vars(host: Option<&str>) -> [&'static str; 2] {
    if host.is_some_and(gh_host_is_enterprise) {
        ["GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN"]
    } else {
        ["GH_TOKEN", "GITHUB_TOKEN"]
    }
}

/// A `gh` command for `gh`: `GH_HOST` set to its host, and its token, or
/// `token` when one is given, in the first variable gh reads for that host.
pub fn gh_command<G: GhProgram + ?Sized>(gh: &G, token: Option<&str>) -> Command {
    let mut cmd = crate::tool_detect::command(gh.program());
    if let Some(host) = gh.host() {
        cmd.env("GH_HOST", host);
    }
    if let Some(tok) = token.or_else(|| gh.token()) {
        cmd.env(gh_token_vars(gh.host())[0], tok);
    }
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_host_is_read_off_the_api_base_as_gh_names_it() {
        for (api, host) in [
            ("https://api.github.com", "github.com"),
            ("https://api.github.com/", "github.com"),
            ("https://ghe.example.com/api/v3/", "ghe.example.com"),
            (
                "https://GHE.example.com:8443/api/v3",
                "ghe.example.com:8443",
            ),
            ("https://api.acme.ghe.com", "acme.ghe.com"),
            ("ghe.example.com/api/v3", "ghe.example.com"),
            (
                "https://x-access-token:t@ghe.example.com/api/v3",
                "ghe.example.com",
            ),
            ("https://API.GitHub.com:443", "github.com"),
            ("https://api.github.com./", "github.com"),
            (
                "https://github.com@ghe.example.com/api/v3",
                "ghe.example.com",
            ),
            ("https://API.Acme.GHE.com", "acme.ghe.com"),
        ] {
            assert_eq!(gh_host_for_api(api).as_deref(), Some(host), "{api}");
        }
        assert_eq!(gh_host_for_api("https:///api"), None);
        assert_eq!(gh_host_for_api(""), None);
        assert!(!gh_host_is_enterprise("GitHub.com"));
        assert!(!gh_host_is_enterprise("github.com:443"));
        assert!(!gh_host_is_enterprise("Acme.GHE.com"));
        assert!(gh_host_is_enterprise("ghe.example.com:8443"));
        assert_eq!(GhCli::for_api(None).host_name(), "github.com");
    }

    #[test]
    fn an_enterprise_host_reads_the_enterprise_token_variables() {
        assert_eq!(gh_token_vars(None), ["GH_TOKEN", "GITHUB_TOKEN"]);
        assert_eq!(
            gh_token_vars(Some("github.com")),
            ["GH_TOKEN", "GITHUB_TOKEN"]
        );
        assert_eq!(
            gh_token_vars(Some("acme.ghe.com")),
            ["GH_TOKEN", "GITHUB_TOKEN"]
        );
        assert_eq!(
            gh_token_vars(Some("github.localhost")),
            ["GH_TOKEN", "GITHUB_TOKEN"]
        );
        assert_eq!(
            gh_token_vars(Some("ghe.example.com:8443")),
            ["GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN"]
        );
    }

    #[test]
    fn a_command_names_the_host_and_hands_the_token_in_the_hosts_variable() {
        let env = |cmd: &Command| -> Vec<(String, String)> {
            cmd.get_envs()
                .filter_map(|(k, v)| Some((k.to_str()?.to_string(), v?.to_str()?.to_string())))
                .collect()
        };
        let ghe = GhCli::for_api(Some("https://ghe.example.com/api/v3")).with_token(Some("t1"));
        let got = env(&gh_command(&ghe, None));
        assert!(
            got.contains(&("GH_HOST".into(), "ghe.example.com".into())),
            "{got:?}"
        );
        assert!(
            got.contains(&("GH_ENTERPRISE_TOKEN".into(), "t1".into())),
            "{got:?}"
        );
        let dotcom = GhCli::for_api(None).with_token(Some(" "));
        let got = env(&gh_command(&dotcom, Some("t2")));
        assert!(
            got.contains(&("GH_HOST".into(), "github.com".into())),
            "{got:?}"
        );
        assert!(got.contains(&("GH_TOKEN".into(), "t2".into())), "{got:?}");
        assert!(env(&gh_command(Path::new("gh"), None)).is_empty());
        assert_eq!(
            ghe.release_page("acme", "widget", "v1.0.0"),
            "https://ghe.example.com/acme/widget/releases/tag/v1.0.0"
        );
        let urls = crate::config::GitHubUrlsConfig {
            api: Some("https://ghe.example.com/api/v3/".into()),
            download: Some("https://web.example.com/".into()),
            ..Default::default()
        };
        let configured = GhCli::for_urls(Path::new("gh"), Some(&urls));
        assert_eq!(configured.host_name(), "ghe.example.com");
        assert_eq!(
            configured.release_page("acme", "widget", "v1.0.0"),
            "https://web.example.com/acme/widget/releases/tag/v1.0.0"
        );
        assert_eq!(
            GhCli::for_urls(Path::new("gh"), None).release_page("a", "b", "v1"),
            "https://github.com/a/b/releases/tag/v1"
        );
    }

    /// Whether `body` builds a gh command itself instead of through
    /// [`gh_command`], which sets the host and the token variable gh reads.
    fn builds_gh_itself(body: &str) -> bool {
        let code = crate::test_helpers::test_sources::without_comments(body);
        crate::test_helpers::test_sources::cached_regex(
            r#"(Command::new|\bcommand)\(\s*&?(\"gh\"|gh(_\w+)?(\.program\(\))?)\s*\)"#,
        )
        .is_match(&code)
    }

    #[test]
    fn a_gh_command_built_by_hand_is_found_in_every_spelling() {
        for body in [
            "fn f() { let mut c = Command::new(\"gh\"); }",
            "fn f() { let c = std::process::Command::new( \"gh\" ); }",
            "fn f(gh_binary: &Path) { let c = Command::new(gh_binary); }",
            "fn f(gh: &Path) { let c = crate::tool_detect::command(gh); }",
            "fn f(gh: &GhCli) { let c = tool_detect::command(gh.program()); }",
            "fn f() { let c = command(&\"gh\"); }",
        ] {
            assert!(builds_gh_itself(body), "{body}");
        }
        for body in [
            "fn f(gh: &GhCli) { let c = gh_command(gh, None); }",
            "fn f() { let c = Command::new(\"git\"); }",
            "fn f() { let c = Command::new(ghost); }",
            "fn f() {\n    // Command::new(\"gh\")\n    let c = gh_command(Path::new(\"gh\"), token);\n}",
        ] {
            assert!(!builds_gh_itself(body), "{body}");
        }
    }

    /// Every gh the workspace runs is built by [`gh_command`], so each one
    /// carries the host `github_urls.api` names and its token in the
    /// variable gh reads for that host.
    #[test]
    fn every_gh_command_is_built_by_the_one_constructor() {
        let mut found = Vec::new();
        for source in crate::test_helpers::test_sources::production_corpus() {
            let own = source.path.ends_with("core/src/git/gh_cli.rs");
            for body in &source.bodies {
                if own && body.contains("pub fn gh_command") {
                    continue;
                }
                if builds_gh_itself(body) {
                    let first = body.lines().next().unwrap_or_default().trim().to_string();
                    found.push(format!("{}: {first}", source.path.display()));
                }
            }
        }
        assert!(
            found.is_empty(),
            "build each gh through anodizer_core::git::gh_command:\n{}",
            found.join("\n")
        );
    }
}
