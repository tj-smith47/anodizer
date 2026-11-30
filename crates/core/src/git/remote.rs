use crate::run::RecordedCommand as _;
use anyhow::Result;
use std::path::Path;

use super::git_output_in;

/// Whether `remote` (e.g. `"origin"`) is configured in the git repo at `cwd`.
///
/// Probes `git remote get-url <remote>` and reports success. Any spawn or
/// non-zero exit (no such remote) maps to
/// `false` so callers can branch on presence without reporting an error.
pub fn has_remote_in(cwd: &Path, remote: &str) -> bool {
    crate::git::git_command()
        .current_dir(cwd)
        .args(["remote", "get-url", remote])
        .recorded_output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// The names of every remote configured in the repository at `cwd`, in
/// `git remote` order; empty when there is none or git cannot be asked.
pub fn remote_names_in(cwd: &Path) -> Vec<String> {
    git_output_in(cwd, &["remote"])
        .map(|out| out.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

/// Trim a remote URL down to the path a parser reads: surrounding
/// whitespace, any trailing `/` (git accepts `…/repo.git/` verbatim), then
/// the `.git` suffix. Returns `None` for an empty URL.
fn normalize_remote_url(url: &str) -> Option<&str> {
    let url = url.trim().trim_end_matches('/');
    if url.is_empty() {
        return None;
    }
    Some(url.strip_suffix(".git").unwrap_or(url))
}

/// The repository a remote URL names, as a key on which two spellings of one
/// remote compare equal: `host/path`, with the scheme, any userinfo, an SSH
/// port, the `.git` suffix and a trailing `/` dropped and the host
/// lower-cased. `ssh://aur@aur.archlinux.org/widget.git`,
/// `aur@aur.archlinux.org:widget.git`, `AUR.archlinux.org:widget.git/` and
/// `https://aur.archlinux.org/widget` are one key. A URL in no recognized
/// shape is returned trimmed, so two unparseable spellings still compare by
/// their text; an empty URL is the empty key.
pub fn remote_identity(url: &str) -> String {
    let Some(url) = normalize_remote_url(url) else {
        return String::new();
    };
    if let Some((host, path)) = split_scheme_url(url).or_else(|| split_scp_url(url)) {
        return format!("{}/{}", host.to_ascii_lowercase(), path.trim_matches('/'));
    }
    url.to_string()
}

/// The web host behind an SSH host name. GitHub and GitLab each serve SSH on
/// port 443 from a dedicated name (`ssh.github.com`, `altssh.gitlab.com`) for
/// networks that block port 22; the repository's pages live on the plain
/// host. Any other name is its own web host.
fn ssh_web_host(host: &str) -> &str {
    match host {
        "ssh.github.com" => "github.com",
        "altssh.gitlab.com" => "gitlab.com",
        other => other,
    }
}

/// Drop a trailing `:port` from a URL authority's host. A bracketed IPv6
/// literal (`[::1]:22`) keeps its brackets and the colons inside them.
fn strip_port(host: &str) -> &str {
    if host.starts_with('[') {
        return host.find(']').map_or(host, |end| &host[..=end]);
    }
    host.split(':').next().unwrap_or(host)
}

/// Split a URL into its scheme (`https://`, `http://`, `ssh://`) and the
/// text after it; `None` for a URL with no such scheme.
fn split_scheme(url: &str) -> Option<(&str, &str)> {
    ["https://", "http://", "ssh://"]
        .iter()
        .find_map(|scheme| url.strip_prefix(scheme).map(|rest| (*scheme, rest)))
}

/// The host of a URL's authority segment under `scheme`, any userinfo
/// dropped. An `ssh://` port is the SSH port and is dropped, and the host is
/// mapped through [`ssh_web_host`]; an `http(s)://` port is the web port and
/// stays.
fn authority_host<'a>(scheme: &str, authority: &'a str) -> &'a str {
    let host = authority.rsplit('@').next().unwrap_or(authority);
    if scheme == "ssh://" {
        ssh_web_host(strip_port(host))
    } else {
        host
    }
}

/// Split a URL with a scheme (`https://`, `http://`, `ssh://`) into
/// `(host, path)`, the host read by [`authority_host`]. `None` when the URL
/// has no such scheme, no host or no path.
fn split_scheme_url(url: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = split_scheme(url)?;
    let slash = rest.find('/')?;
    let host = authority_host(scheme, &rest[..slash]);
    let path = &rest[slash + 1..];
    if host.is_empty() || path.is_empty() {
        return None;
    }
    Some((host, path))
}

/// Split a scp-style `user@host:path` or `host:path` URL into `(host, path)`,
/// any userinfo dropped and the host mapped through [`ssh_web_host`]. The
/// host is the segment before the first colon when it holds no path
/// separator (which would make it a local path or a Windows drive) and names
/// a host (`@` or `.`); `None` otherwise, or with an empty path.
fn split_scp_url(url: &str) -> Option<(&str, &str)> {
    scp_parts(url).map(|(host, path)| (ssh_web_host(host), path))
}

/// The host and path of a scp-style `user@host:path` or `host:path` URL as
/// written, any userinfo dropped; `None` for any other shape (see
/// [`split_scp_url`]). The userinfo is the text before the first `@` when it
/// holds no `/`; one holding a `:` is a `user:password` pair, which the scp
/// form has no syntax for, so the URL is not read as scp.
fn scp_parts(url: &str) -> Option<(&str, &str)> {
    let user = url.find('@').filter(|&at| !url[..at].contains(['/', '\\']));
    if user.is_some_and(|at| url[..at].contains(':')) {
        return None;
    }
    let host_start = user.map_or(0, |at| at + 1);
    // A bracketed IPv6 host carries colons of its own; the separating colon
    // is the first one after its closing bracket.
    let split_at = if url[host_start..].starts_with('[') {
        let close = host_start + url[host_start..].find(']')?;
        close + url[close..].find(':')?
    } else {
        host_start + url[host_start..].find(':')?
    };
    let (host, path) = (&url[host_start..split_at], &url[split_at + 1..]);
    if host.is_empty()
        || host.contains(['/', '\\'])
        || !(user.is_some() || host.contains('.'))
        || path.is_empty()
    {
        return None;
    }
    Some((host, path))
}

/// A git remote URL as it may be printed. A URL with a scheme goes through
/// [`display_url`](crate::http::display_url), which masks its userinfo,
/// query values and fragment, except a `file://` URL, which prints as
/// `file://<path>`; a scp-style `[user@]host:path` prints as `host:path`;
/// a remote holding both `@` and `:` in any other shape (a
/// `user:TOKEN@host:path`) goes through `display_url` too; a value written
/// as a local path (starting with `/`, `\\`, `.` or a drive letter) and
/// anything else prints as written. The scp form has no
/// password syntax and a path names a directory, so neither carries a
/// secret, and printing them names the remote the user has to fix.
pub(crate) fn display_remote(url: &str) -> String {
    let url = url.trim();
    if url.contains("://") {
        if let Ok(parsed) = reqwest::Url::parse(url)
            && parsed.scheme() == "file"
        {
            return format!("file://{}", parsed.path());
        }
        return crate::http::display_url(url);
    }
    if is_local_path(url) {
        return url.to_string();
    }
    match scp_parts(url) {
        Some((host, path)) => format!("{host}:{path}"),
        // `user:password@host:path` is no scp remote and no local path; the
        // URL parser masks its userinfo or refuses it whole.
        None if url.contains('@') && url.contains(':') => crate::http::display_url(url),
        None => url.to_string(),
    }
}

/// Whether `url` is written as a local path: absolute (`/`, `\\`),
/// relative (`.`), or a Windows drive (`C:\\`, `C:/`), whatever `@` or `:`
/// a directory name holds.
fn is_local_path(url: &str) -> bool {
    let bytes = url.as_bytes();
    url.starts_with(['/', '\\', '.'])
        || (bytes.len() > 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/'))
}

/// The host a remote or API URL names, lower-cased, with any userinfo and
/// any port dropped and the port-443 SSH names mapped through
/// `ssh_web_host`, so a remote and an API base on one machine compare
/// equal whatever port each uses. The path is not required, so
/// `https://api.github.com/` names `api.github.com`. `None` for a URL with
/// no host: a local path, a Windows drive, an empty string.
pub fn remote_host(url: &str) -> Option<String> {
    let url = url.trim();
    let host = match split_scheme(url) {
        Some((scheme, rest)) => authority_host(scheme, rest.split('/').next().unwrap_or(rest)),
        None => split_scp_url(url)?.0,
    };
    let host = strip_port(host);
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

/// The `origin` URL as git expands it (`url.<base>.insteadOf`), then as
/// written in the config; the first that `parse` reads is returned. A
/// rewrite to a local mirror leaves the written URL naming the repository.
/// Errors when the repository has no `origin`; `Ok(Err(url))` hands back the
/// expanded URL when neither parses, for the caller's message.
fn parse_origin<T>(cwd: &Path, parse: impl Fn(&str) -> Option<T>) -> Result<Result<T, String>> {
    let expanded = git_output_in(cwd, &["remote", "get-url", "origin"])?;
    let written = git_output_in(cwd, &["config", "--get", "remote.origin.url"]).ok();
    let parsed = [Some(expanded.as_str()), written.as_deref()]
        .into_iter()
        .flatten()
        .find_map(&parse);
    Ok(parsed.ok_or(expanded))
}

/// The host of the `origin` remote configured in `cwd`; `None` when there is
/// no such remote or its URL names no host.
pub fn detect_origin_remote_host_in(cwd: &Path) -> Option<String> {
    parse_origin(cwd, remote_host).ok()?.ok()
}

/// Parse owner and repo name from a GitHub remote URL.
/// Supports HTTPS (`https://github.com/owner/repo.git`) and both SSH
/// spellings (`git@github.com:owner/repo.git`,
/// `ssh://git@github.com/owner/repo.git`).
pub(crate) fn parse_github_remote(url: &str) -> Option<(String, String)> {
    let url = normalize_remote_url(url)?;

    // HTTPS, ssh:// and scp-like SSH, the host read whatever its case
    let (host, path) = split_scheme_url(url).or_else(|| split_scp_url(url))?;
    let host = strip_port(host);
    if !(host.eq_ignore_ascii_case(crate::github_host::GITHUB_HOST)
        || host.eq_ignore_ascii_case("ssh.github.com"))
    {
        return None;
    }
    let parts: Vec<&str> = path.splitn(3, '/').collect();
    if parts.len() >= 2 && !parts[0].is_empty() && !parts[1].is_empty() {
        return Some((parts[0].to_string(), parts[1].to_string()));
    }

    None
}

/// Get the GitHub owner/name from the `origin` remote configured in `cwd`.
///
/// Runs `git remote get-url origin` with an explicit `current_dir` so callers
/// (including tests against a temporary fixture repo) don't have to
/// mutate the process-wide cwd.
pub(crate) fn detect_github_repo_in(cwd: &Path) -> Result<(String, String)> {
    parse_origin(cwd, parse_github_remote)?.map_err(|url| {
        anyhow::anyhow!(
            "could not parse GitHub owner/repo from the origin remote {}",
            display_remote(&url)
        )
    })
}

/// Parse owner and repo from any git remote URL, regardless of host.
///
/// Supports HTTPS (`https://host/owner/repo.git`) and both SSH spellings
/// (`git@host:owner/repo.git`, `ssh://git@host/owner/repo.git`). Returns
/// `(owner, repo)` with `.git` suffix stripped; nested groups keep every
/// segment but the last in `owner`.
///
/// This is a host-agnostic version of [`parse_github_remote`], suitable for
/// GitLab, Gitea, and other SCM providers.
pub(crate) fn parse_remote_owner_repo(url: &str) -> Option<(String, String)> {
    let url = normalize_remote_url(url)?;

    // https://host/owner/repo, https://host/group/subgroup/repo, ssh://git@host/owner/repo
    if let Some((_, path)) = split_scheme_url(url) {
        // For nested groups (e.g. group/subgroup/repo), the owner is everything
        // up to the last slash.
        let last_slash = path.rfind('/')?;
        let owner = &path[..last_slash];
        let repo = &path[last_slash + 1..];
        if !owner.is_empty() && !repo.is_empty() {
            return Some((owner.to_string(), repo.to_string()));
        }
        return None;
    }

    let (_, path) = split_scp_url(url)?;
    let last_slash = path.rfind('/')?;
    let owner = &path[..last_slash];
    let repo = &path[last_slash + 1..];
    (!owner.is_empty() && !repo.is_empty()).then(|| (owner.to_string(), repo.to_string()))
}

/// Convert a git remote URL into its web base (`https://host/owner/repo`),
/// regardless of SCM host.
///
/// Accepts HTTPS (`https://host/owner/repo.git`) and both SSH spellings
/// (`git@host:owner/repo.git`, `ssh://git@host/owner/repo.git`), normalizes
/// each to `https://host/owner/repo` (no `.git` suffix), and preserves
/// nested groups (`group/subgroup/repo`). Returns `None` when the URL has no
/// recognizable host or path.
///
/// This is the host-preserving counterpart of `parse_remote_owner_repo`:
/// it keeps the host so callers (e.g. changelog compare-link footers) can
/// build links against a self-hosted GitLab/Gitea instead of assuming
/// `github.com`.
pub fn parse_remote_web_base(url: &str) -> Option<String> {
    let url = normalize_remote_url(url)?;

    // https://, http://, ssh://: the scheme becomes https and userinfo is
    // dropped. An ssh:// port is dropped with it; an http(s):// port is the
    // web port and stays in the base.
    if let Some((host, path)) = split_scheme_url(url) {
        return Some(format!("https://{}/{}", host, path));
    }

    let (host, path) = split_scp_url(url)?;
    (!host.is_empty()).then(|| format!("https://{host}/{path}"))
}

/// Get the web base (`https://host/owner/repo`) for the `origin` remote
/// configured in `cwd`, regardless of SCM host.
///
/// Path-taking helper used to build host-correct compare links (changelog
/// footers) for self-hosted GitLab/Gitea as well as github.com.
pub fn detect_remote_web_base_in(cwd: &Path) -> Result<String> {
    parse_origin(cwd, parse_remote_web_base)?.map_err(|url| {
        anyhow::anyhow!(
            "could not parse a web base from the origin remote {}",
            display_remote(&url)
        )
    })
}

/// Get the owner/repo from the `origin` remote configured in `cwd`,
/// regardless of SCM host.
///
/// Uses `parse_remote_owner_repo` which works with any git hosting provider
/// (GitHub, GitLab, Gitea, etc.).
pub(crate) fn detect_owner_repo_in(cwd: &Path) -> Result<(String, String)> {
    parse_origin(cwd, parse_remote_owner_repo)?.map_err(|url| {
        anyhow::anyhow!(
            "could not parse owner/repo from the origin remote {}",
            display_remote(&url)
        )
    })
}

/// The remote a repository releases from, which every reader of a tag
/// family's newest tag lists and `anodizer tag` pushes to and plans from
/// unless `--push-remote` names another (see [`release_remote_choice_in`]).
pub fn release_remote_in(cwd: &Path, config: &crate::config::Config) -> String {
    release_remote_choice_in(cwd, config).name
}

/// The remote [`release_remote_in`] names, and the repository the config
/// names when no remote matched it and `origin` stands in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseRemote {
    /// The remote's name.
    pub name: String,
    /// `owner/name (host)` of the release repository no remote names; `None`
    /// when a remote matched or the config names no repository.
    pub unmatched: Option<String>,
    /// The release repository the config names, its owner and name rendered
    /// ([`release_repository`]); `None` when the config names none or it
    /// does not render outside a run.
    pub repository: Option<ReleaseRepository>,
}

/// The repository a release goes to, as the release owner crate's
/// `release:` block (else the top-level one) names it, owner and name
/// rendered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseRepository {
    /// The forge block that names it.
    pub forge: crate::scm::ScmTokenType,
    /// The rendered owner.
    pub owner: String,
    /// The rendered name.
    pub name: String,
}

impl ReleaseRemote {
    /// The remote `name` (a `--push-remote`, or `origin` with no config to
    /// read), carrying the release repository `config` names.
    pub fn named(name: &str, config: Option<&crate::config::Config>) -> Self {
        Self {
            name: name.to_string(),
            unmatched: None,
            repository: config.and_then(release_repository),
        }
    }

    /// The GitHub `owner/name` of the release: the rendered repository a
    /// `github` block names, else the one `origin` names (a github.com URL,
    /// or a URL on any host when `any_host`, as an Enterprise Server's
    /// remote is), so the slug and the remote come from one resolution.
    pub fn github_slug_in(&self, cwd: &Path, any_host: bool) -> Result<super::RepoSlug> {
        let (owner, name) = self
            .repository
            .as_ref()
            .filter(|r| r.forge == crate::scm::ScmTokenType::GitHub)
            .map(|r| (r.owner.as_str(), r.name.as_str()))
            .unzip();
        if any_host {
            super::resolve_repo_slug_in(owner, name, cwd)
        } else {
            super::resolve_github_slug_in(owner, name, cwd)
        }
    }

    /// The warning for a release repository no remote names, which every
    /// command reading the release remote prints once.
    pub fn fallback_warning(&self) -> Option<String> {
        self.unmatched.as_ref().map(|repository| {
            format!(
                "no remote names the release repository {repository}, so tags are read from \
                 '{name}'; add a remote for the repository, or name it with `anodizer tag \
                 --push-remote <remote>`",
                name = self.name
            )
        })
    }

    /// Print [`Self::fallback_warning`] once per process: a warning on a run
    /// that publishes or pushes, a verbose line on a rehearsal.
    pub fn report_fallback(&self, log: &crate::log::StageLogger, rehearsal: bool) {
        if let Some(warning) = self.fallback_warning() {
            super::tags::report_once(log, rehearsal, &warning);
        }
    }
}

/// Which remote names the repository the release goes to (the `github`,
/// `gitlab` or `gitea` block of the release owner crate's `release:`, else of
/// the top-level `release:`), `origin` first when several do:
///
/// 1. a remote on that forge's host ([`release_forge_hosts`]) whose path,
///    after the forge's own base path (a `github_urls.download` of
///    `https://corp.example/git/`), is the repository;
/// 2. else an ssh remote written without a port whose host is no known
///    forge host, which is how an ssh config `Host` alias
///    (`git@github-work:acme/proj.git`) reads, when `ssh -G` resolves the
///    alias to one of the forge's hosts; a mirror on another forge
///    (gitlab.com, a configured GitLab or Gitea host) is never it, and
///    without ssh on `PATH` no alias is.
///
/// `origin` when the config names no repository (the release then infers it
/// from `origin`), and `origin` with [`ReleaseRemote::unmatched`] set when no
/// remote names it.
pub fn release_remote_choice_in(cwd: &Path, config: &crate::config::Config) -> ReleaseRemote {
    const ORIGIN: &str = "origin";
    // A templated owner or name is matched as the release renders it; one
    // that cannot render here (it reads a variable only a run sets) names
    // no repository this reader can match, so `origin` stands in unremarked.
    let Some(release) = release_repository(config) else {
        return ReleaseRemote::named(ORIGIN, None);
    };
    let remote = |name: &str, unmatched: Option<String>| ReleaseRemote {
        name: name.to_string(),
        unmatched,
        repository: Some(release.clone()),
    };
    let forge = release.forge;
    let repo = &release;
    let hosts = release_forge_hosts(config, forge);
    let base_path = forge_base_path(&crate::download_url::forge_download_base(config, forge));
    let names_repo = |url: &str| {
        parse_remote_owner_repo(url).is_some_and(|(owner, name)| {
            let owner = base_path
                .as_deref()
                .and_then(|base| {
                    owner
                        .get(..base.len())
                        .filter(|head| head.eq_ignore_ascii_case(base))
                        .and_then(|_| owner[base.len()..].strip_prefix('/'))
                })
                .unwrap_or(&owner);
            owner.eq_ignore_ascii_case(&repo.owner) && name.eq_ignore_ascii_case(&repo.name)
        })
    };
    let other_forges = known_forge_hosts(config);
    let mut remotes = remote_names_in(cwd);
    remotes.sort_by_key(|r| r != ORIGIN);
    // The URL as written and as git expands it (`url.<base>.insteadOf`) both
    // name the repository; either one matching is enough.
    let urls: Vec<(String, Vec<String>)> = remotes
        .into_iter()
        .map(|remote| {
            let key = format!("remote.{remote}.url");
            let urls = [
                git_output_in(cwd, &["config", "--get", &key]),
                git_output_in(cwd, &["remote", "get-url", &remote]),
            ]
            .into_iter()
            .flatten()
            .collect();
            (remote, urls)
        })
        .collect();
    let on_forge = |url: &String| {
        remote_host(url).is_some_and(|host| hosts.contains(&host)) && names_repo(url)
    };
    let through_alias = |url: &String| {
        names_repo(url)
            && ssh_alias_host(url).is_some_and(|host| {
                !other_forges.contains(&host)
                    && ssh_config_host(&host).is_some_and(|real| hosts.contains(&real))
            })
    };
    let found = urls
        .iter()
        .find(|(_, urls)| urls.iter().any(on_forge))
        .or_else(|| urls.iter().find(|(_, urls)| urls.iter().any(through_alias)));
    // With no `origin` the clone's own tags are all a reader has, which no
    // warning about another remote would change.
    let has_origin = urls.iter().any(|(remote, _)| remote == ORIGIN);
    match found {
        Some((name, _)) => remote(name, None),
        None if !has_origin => remote(ORIGIN, None),
        None => remote(
            ORIGIN,
            Some(format!(
                "{}/{} ({})",
                repo.owner,
                repo.name,
                hosts.first().map_or("its forge", String::as_str)
            )),
        ),
    }
}

/// The repository the release goes to: the first of the `github`, `gitlab`
/// and `gitea` blocks of the release owner crate's `release:` (else of the
/// top-level `release:`) naming an owner and a name, both rendered by
/// [`rendered_repository`]; `None` when no block names both or they do not
/// render.
fn release_repository(config: &crate::config::Config) -> Option<ReleaseRepository> {
    use crate::scm::ScmTokenType;
    let r = config.owner_release()?;
    let (repo, forge) = [
        (&r.github, ScmTokenType::GitHub),
        (&r.gitlab, ScmTokenType::GitLab),
        (&r.gitea, ScmTokenType::Gitea),
    ]
    .into_iter()
    .find_map(|(repo, forge)| repo.as_ref().map(|repo| (repo, forge)))
    .filter(|(repo, _)| !repo.owner.is_empty() && !repo.name.is_empty())?;
    let (owner, name) = rendered_repository(&repo.owner, &repo.name, config)?;
    Some(ReleaseRepository { forge, owner, name })
}

/// `owner` and `name` rendered against the environment, the config's `env:`
/// and its `variables:` (each rendered in key order, as a run renders them)
/// and `ProjectName`; `None` when either does not render or renders empty.
fn rendered_repository(
    owner: &str,
    name: &str,
    config: &crate::config::Config,
) -> Option<(String, String)> {
    use crate::template::{TemplateVars, render};
    if !owner.contains("{{") && !name.contains("{{") {
        return Some((owner.to_string(), name.to_string()));
    }
    let mut vars = TemplateVars::new();
    vars.set("ProjectName", &config.project_name);
    for entry in config.env.iter().flatten() {
        if let Some((key, value)) = entry.split_once('=') {
            vars.set_env(key, &render(value, &vars).ok()?);
        }
    }
    for (key, value) in config.variables.iter().flatten() {
        let rendered = render(value, &vars).ok()?;
        vars.set_custom_var(key, &rendered);
    }
    let owner = render(owner, &vars).ok()?;
    let name = render(name, &vars).ok()?;
    (!owner.trim().is_empty() && !name.trim().is_empty()).then_some((owner, name))
}

/// The path of a forge's web base (`git` for `https://corp.example/git/`),
/// `None` when it sits at the host's root.
fn forge_base_path(base: &str) -> Option<String> {
    let (_, path) = split_scheme_url(base.trim().trim_end_matches('/'))?;
    let path = path.trim_matches('/');
    (!path.is_empty()).then(|| path.to_string())
}

/// How long `ssh -G <alias>` may take to print the config it resolves for an
/// ssh config `Host` alias before the alias is read as no release remote,
/// so `origin` stands in with its warning.
pub const SSH_CONFIG_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The host of an ssh remote that may be an ssh config `Host` alias: a
/// scp-style `[user@]host:path`, or an `ssh://` URL with no port, its host
/// lower-cased; `None` for any other remote.
fn ssh_alias_host(url: &str) -> Option<String> {
    let url = url.trim();
    let host = match split_scheme(url) {
        Some(("ssh://", rest)) => {
            let authority = rest.split('/').next()?;
            let host = authority.rsplit('@').next().unwrap_or(authority);
            if host != strip_port(host) {
                return None;
            }
            host
        }
        Some(_) => return None,
        None => scp_parts(url)?.0,
    };
    (!host.is_empty()).then(|| ssh_web_host(&host.to_ascii_lowercase()).to_string())
}

/// The host an ssh config `Host` alias connects to, as `ssh -G <alias>`
/// prints its `hostname` (lower-cased, GitHub's ssh host read as
/// github.com); `None` when ssh is not on `PATH`, refuses the name, or
/// prints no `hostname`, or does not answer within [`SSH_CONFIG_READ_TIMEOUT`].
/// `-G` prints the resolved config and connects to nothing, but it runs the
/// command of a `Match exec` block, which can wait on a network or a prompt.
fn ssh_config_host(alias: &str) -> Option<String> {
    if alias.starts_with('-') {
        return None;
    }
    let mut cmd = crate::tool_detect::command("ssh");
    cmd.args(["-G", alias]).stdin(std::process::Stdio::null());
    let quiet = crate::log::StageLogger::new("ssh", crate::log::Verbosity::Quiet);
    let out = crate::run::run_capture_timeout(
        &mut cmd,
        &quiet,
        &format!("ssh -G {alias}"),
        crate::run::fixed_limit(SSH_CONFIG_READ_TIMEOUT),
    )
    .ok()
    .filter(|out| out.status.success())?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("hostname "))
        .map(|host| ssh_web_host(&host.trim().to_ascii_lowercase()).to_string())
}

/// Every host a forge is known to serve from: github.com, gitlab.com and the
/// default Gitea instance, and each forge's configured web and API hosts.
fn known_forge_hosts(config: &crate::config::Config) -> Vec<String> {
    use crate::scm::ScmTokenType;
    let mut hosts: Vec<String> = [
        crate::github_host::GITHUB_WEB,
        "https://gitlab.com",
        crate::gitea_url::DEFAULT_GITEA_INSTANCE,
    ]
    .into_iter()
    .filter_map(remote_host)
    .collect();
    for forge in [
        ScmTokenType::GitHub,
        ScmTokenType::GitLab,
        ScmTokenType::Gitea,
    ] {
        hosts.extend(release_forge_hosts(config, forge));
    }
    hosts.sort();
    hosts.dedup();
    hosts
}

/// The hosts a remote of the release repository on `forge` may name, each
/// as [`remote_host`] reads it: the forge's web host
/// ([`crate::download_url::forge_download_base`]: `github_urls`, else
/// github.com; `gitlab_urls.download`, else gitlab.com; `gitea_urls`, else
/// the default instance) and the host of its configured API, so a GitHub
/// Enterprise or self-hosted remote matches with or without a port.
pub fn release_forge_hosts(
    config: &crate::config::Config,
    forge: crate::scm::ScmTokenType,
) -> Vec<String> {
    use crate::scm::ScmTokenType;
    let api = match forge {
        ScmTokenType::GitHub => config.github_urls.as_ref().and_then(|u| u.api.clone()),
        ScmTokenType::GitLab => config.gitlab_urls.as_ref().and_then(|u| u.api.clone()),
        ScmTokenType::Gitea => config.gitea_urls.as_ref().and_then(|u| u.api.clone()),
    };
    let mut hosts: Vec<String> = [
        remote_host(&crate::download_url::forge_download_base(config, forge)),
        api.as_deref().and_then(remote_host),
    ]
    .into_iter()
    .flatten()
    .collect();
    hosts.dedup();
    hosts
}
