use crate::run::RecordedCommand as _;
use anyhow::{Context as _, Result, bail};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use super::git_output_in;
use super::slug::RepoSlug;
use super::tags::create_and_push_tag_in;

/// GET a GitHub API endpoint via the `gh` CLI (single request, no pagination).
///
/// Returns the parsed JSON response. Useful for endpoints that return a single
/// object (e.g. the Compare API) and no paginated array.
pub fn gh_api_get(endpoint: &str, token: Option<&str>) -> Result<serde_json::Value> {
    gh_api_get_with_binary(Path::new("gh"), endpoint, token)
}

/// GET a GitHub API endpoint via `gh_binary` (single request, no pagination).
///
/// Path-taking sibling of [`gh_api_get`] so tests can point at a missing or
/// stub binary inside a `tempfile::tempdir()` without mutating `PATH`.
/// When `gh_binary` has no separator (e.g. `Path::new("gh")`),
/// [`Command::new`](std::process::Command::new) falls back to a PATH lookup — the production
/// behavior — so the wrapper is a true no-op in normal use.
pub fn gh_api_get_with_binary(
    gh_binary: &Path,
    endpoint: &str,
    token: Option<&str>,
) -> Result<serde_json::Value> {
    let env: Vec<(String, String)> = std::env::vars().collect();
    gh_api_get_with_binary_with_env(gh_binary, endpoint, token, &env)
}

/// Env-injectable sibling of [`gh_api_get_with_binary`], mirroring the
/// [`resolve_github_token`]/[`resolve_github_token_with_env`] split: `env`
/// stands in for `std::env::vars()` when redacting the bailed error message,
/// so a test asserting on the raw `gh` stderr text does not depend on the
/// real ambient process environment (which may contain secret-suffixed
/// values that happen to collide with the asserted substring).
pub fn gh_api_get_with_binary_with_env(
    gh_binary: &Path,
    endpoint: &str,
    token: Option<&str>,
    env: &[(String, String)],
) -> Result<serde_json::Value> {
    let mut cmd = crate::tool_detect::command(gh_binary);
    cmd.args(["api", endpoint]);
    if let Some(tok) = token {
        cmd.env("GITHUB_TOKEN", tok);
    }
    let output = gh_output(&mut cmd, gh_binary)?;
    if !output.status.success() {
        let stderr_raw = String::from_utf8_lossy(&output.stderr);
        let raw = format!("gh api GET {} failed: {}", endpoint, stderr_raw.trim());
        return Err(gh_failure(
            redact_gh_stderr_with_env(&raw, token, env),
            &stderr_raw,
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(&stdout).context("failed to parse gh api response")
}

/// An HTTP status GitHub answered a request with.
///
/// A client attaches it to the error of a failed request, so a caller reads
/// the status with [`github_http_status`] instead of matching a number in
/// the error text, where a URL, a repository name or a cause could carry it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubHttpStatus {
    /// The HTTP status code.
    pub status: u16,
    /// The message the error prints.
    pub message: String,
}

impl std::fmt::Display for GitHubHttpStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for GitHubHttpStatus {}

/// The HTTP status a [`GitHubHttpStatus`] anywhere in `err`'s chain carries.
pub fn github_http_status(err: &anyhow::Error) -> Option<u16> {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<GitHubHttpStatus>())
        .map(|s| s.status)
}

/// The status gh names on its own last stderr line (`gh: Not Found (HTTP 404)`).
pub fn gh_stderr_status(stderr: &str) -> Option<u16> {
    let last = stderr.lines().rev().find(|l| !l.trim().is_empty())?;
    let rest = &last[last.rfind("(HTTP ")? + "(HTTP ".len()..];
    let code = rest.get(..3)?;
    if rest[3..].starts_with(')') && code.bytes().all(|b| b.is_ascii_digit()) {
        code.parse().ok()
    } else {
        None
    }
}

/// The error for a gh call that ran and failed: the status gh named, when
/// it named one, travels as a [`GitHubHttpStatus`].
fn gh_failure(message: String, stderr: &str) -> anyhow::Error {
    match gh_stderr_status(stderr) {
        Some(status) => anyhow::Error::new(GitHubHttpStatus { status, message }),
        None => anyhow::anyhow!("{message}"),
    }
}

/// Every release of `owner/repo`, as `(id, tag)` pairs, read to the last
/// page. GitHub answers 404 for a release the credential cannot see as well
/// as for one that does not exist, and lists draft releases only to a
/// credential that can push, so the listing is made only after the
/// repository answers that the credential gh holds can push: a 404 is then
/// read as absent only when the release is on no page.
///
/// GitHub's repository schema marks `permissions` optional and describes
/// none of its fields, and its releases docs say only that "users with push
/// access" are listed draft releases; neither says whether a fine-grained
/// personal access token's own Contents grant narrows what its user's role
/// allows. So a credential with a user login (`GET /user`: an OAuth token,
/// a classic or a fine-grained personal access token) is taken to see the drafts only when `permissions.push` is
/// not `false` and `GET /repos/{owner}/{repo}/collaborators/{login}/permission`
/// gives the login `admin`, `maintain` or `write`, the role GitHub
/// calculates from every grant. An installation token (a GitHub App's, or
/// Actions' `GITHUB_TOKEN`) has no login (`GET /user` answers 403), so for
/// it `permissions.push = true` is the proof, and a repository answer with
/// no `permissions` proves nothing. A credential is taken to be an
/// installation token only when the token gh holds (`gh auth token`) starts
/// with `ghs_` or `GET /user` answers GitHub's "Resource not accessible by
/// integration": a rate limit and an SSO enforcement answer 403 as well.
///
/// A fine-grained personal access token (`github_pat_`) and a GitHub App
/// user-to-server token (`ghu_`, whose access is the intersection of its
/// user's role and the App's permissions) carry a grant of their own, which
/// the role does not show, so their listing is proof only when the release
/// run recorded that its token's listing held its own release while it was
/// a draft (`recorded`, held `true`), and the token gh holds is that token:
/// its SHA-256 equals the recorded fingerprint. A read of the release by id
/// cannot stand in: after the delete, or for the release whose 404 is being
/// confirmed, it answers 404 whatever the credential sees. A recorded
/// `false`, a record of another token, a record naming no token and no
/// record leave the listing unproven. A token gh cannot name is held to the
/// same record, which it can never match.
///
/// # Errors
///
/// The repository lookup or a page fails, or the credential cannot be shown
/// to push to the repository (its listing would hide the drafts).
pub fn gh_list_releases_with_binary(
    gh_binary: &Path,
    owner: &str,
    repo: &str,
    recorded: &crate::publish_evidence::DraftListingRecords,
) -> Result<Vec<(u64, String)>> {
    let token = gh_auth_token(gh_binary);
    let credential = GhCredential::of(token.as_deref());
    let live = token.as_deref().map(token_sha256);
    drop(token);
    let repository = format!("/repos/{owner}/{repo}");
    let info = gh_api_get_with_binary(gh_binary, &repository, None)?;
    let pushes = match info.get("permissions").filter(|p| !p.is_null()) {
        Some(permissions) => {
            let can_push = permissions.get("push").and_then(serde_json::Value::as_bool);
            if can_push != Some(true) {
                bail!(
                    "the credential gh holds cannot push to {owner}/{repo} (GET {repository} \
                     answered permissions.push = {}), so its listing would leave out draft \
                     releases",
                    can_push.map_or_else(|| "absent".to_string(), |b| b.to_string())
                );
            }
            true
        }
        None => false,
    };
    collaborator_can_push(gh_binary, owner, repo, pushes, credential)?;
    let endpoint = format!("{repository}/releases?per_page=100");
    let items = gh_api_get_paginated_with_binary(gh_binary, &endpoint, None)?;
    let listed = items
        .iter()
        .map(|r| {
            (|| {
                Some((
                    r.get("id")?.as_u64()?,
                    r.get("tag_name")?.as_str()?.to_string(),
                ))
            })()
            .with_context(|| format!("gh api GET {endpoint} listed a release with no id or tag"))
        })
        .collect::<Result<Vec<_>>>()?;
    if credential.proved_by_its_draft_listing() {
        recorded_draft_listing(owner, repo, credential, live.as_deref(), recorded)?;
    }
    Ok(listed)
}

/// The kind of credential gh holds, read from the prefix of the token
/// `gh auth token` prints; the token itself is neither kept nor printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GhCredential {
    /// `github_pat_`: a fine-grained personal access token.
    FineGrained,
    /// `ghs_`: an installation token (a GitHub App's, or Actions' `GITHUB_TOKEN`).
    Installation,
    /// `ghu_`: a GitHub App user-to-server token, limited to what both its
    /// user and the App may do.
    UserToServer,
    /// A classic personal access token (`ghp_`, or the 40-hex-digit form
    /// GitHub issued before prefixes) or an OAuth token (`gho_`).
    Other,
    /// A token with no prefix anodizer knows (a GitHub Enterprise Server
    /// token, a newer format): what it grants cannot be named, so it is held
    /// to the record like a fine-grained token.
    Unnamed,
    /// `gh auth token` failed or printed nothing.
    Unknown,
}

impl GhCredential {
    /// Every kind, in the order the GitHub Releases page's credential table
    /// lists them.
    #[cfg(test)]
    const ALL: [GhCredential; 6] = [
        GhCredential::Other,
        GhCredential::FineGrained,
        GhCredential::UserToServer,
        GhCredential::Installation,
        GhCredential::Unnamed,
        GhCredential::Unknown,
    ];

    /// The token prefixes that name this kind.
    fn prefixes(self) -> &'static [&'static str] {
        match self {
            GhCredential::FineGrained => &["github_pat_"],
            GhCredential::Installation => &["ghs_"],
            GhCredential::UserToServer => &["ghu_"],
            GhCredential::Other => &["ghp_", "gho_"],
            GhCredential::Unnamed | GhCredential::Unknown => &[],
        }
    }

    /// The kind of `token` (trimmed), `Unknown` for none or a blank one.
    fn of(token: Option<&str>) -> Self {
        let Some(t) = token.map(str::trim).filter(|t| !t.is_empty()) else {
            return GhCredential::Unknown;
        };
        let legacy_classic = t.len() == 40 && t.bytes().all(|b| b.is_ascii_hexdigit());
        if legacy_classic {
            return GhCredential::Other;
        }
        [
            GhCredential::FineGrained,
            GhCredential::Installation,
            GhCredential::UserToServer,
            GhCredential::Other,
        ]
        .into_iter()
        .find(|kind| kind.prefixes().iter().any(|p| t.starts_with(p)))
        .unwrap_or(GhCredential::Unnamed)
    }

    /// Whether a listing read with this kind of token is proof only through
    /// the release run's record of the same token's listing: a fine-grained
    /// or user-to-server grant can hide drafts its user's role shows, and a
    /// token of no known prefix, or none at all, is held to the same record.
    fn proved_by_its_draft_listing(self) -> bool {
        matches!(
            self,
            GhCredential::FineGrained
                | GhCredential::UserToServer
                | GhCredential::Unnamed
                | GhCredential::Unknown
        )
    }

    /// The kind as a recorded fingerprint names it.
    fn label(self) -> &'static str {
        match self {
            GhCredential::FineGrained => "fine-grained personal access token",
            GhCredential::Installation => "installation token",
            GhCredential::UserToServer => "GitHub App user-to-server token",
            GhCredential::Other => "classic or OAuth token",
            GhCredential::Unnamed => "token of no known kind",
            GhCredential::Unknown => "no token",
        }
    }
}

/// The token gh holds (`gh auth token`, trimmed), `None` when it prints none.
fn gh_auth_token(gh_binary: &Path) -> Option<String> {
    let mut cmd = crate::tool_detect::command(gh_binary);
    cmd.args(["auth", "token"]);
    match cmd.recorded_output() {
        Ok(out) if out.status.success() => {
            Some(String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|t| !t.is_empty())
        }
        _ => None,
    }
}

fn token_sha256(token: &str) -> String {
    use sha2::Digest;
    crate::hashing::hex_lower(&sha2::Sha256::digest(token.trim().as_bytes()))
}

/// The fingerprint a release run records for the token that read its
/// releases listing: the SHA-256 of the trimmed token and its kind, so a
/// later rollback can tell whether gh holds the same token without the
/// token being kept.
pub fn credential_fingerprint(token: &str) -> crate::publish_evidence::CredentialFingerprint {
    crate::publish_evidence::CredentialFingerprint {
        sha256: token_sha256(token),
        kind: GhCredential::of(Some(token)).label().to_string(),
    }
}

/// The fingerprint a release run records beside its draft listing for
/// `token`: only for the kinds whose rollback reads it (fine-grained,
/// user-to-server, a token of no known prefix). An installation token
/// expires within an hour (Actions' `GITHUB_TOKEN` when its job ends) and is
/// proved by `permissions.push`, and a classic or OAuth token is proved by
/// its role, so their hash is not kept.
pub fn draft_listing_fingerprint(
    token: &str,
) -> Option<crate::publish_evidence::CredentialFingerprint> {
    GhCredential::of(Some(token))
        .proved_by_its_draft_listing()
        .then(|| credential_fingerprint(token))
}

/// The order the release takes a repository's GitHub token in, as the
/// GitHub Releases and Promote pages list it and the rollback remedy names
/// it.
pub const REPOSITORY_TOKEN_ORDER: [&str; 3] = [
    "the crate's own `release.github.token`",
    "the `release.github.token` of another crate whose `release.github` names the same repository",
    "the run token: `--token`, then `ANODIZER_GITHUB_TOKEN`, `GITHUB_TOKEN` and `GH_TOKEN`, then the GitHub token file",
];

/// Where a rollback gets the token the release used: every rollback call
/// runs through gh, which reads `GH_TOKEN`, then `GITHUB_TOKEN`, then its
/// own login, while the release took its token in
/// [`REPOSITORY_TOKEN_ORDER`].
pub fn rollback_token_remedy() -> String {
    let order: Vec<String> = REPOSITORY_TOKEN_ORDER
        .iter()
        .map(|item| item.replace('`', ""))
        .collect();
    format!(
        "set GH_TOKEN to the token that released (the release took {}; gh reads GH_TOKEN, \
         then GITHUB_TOKEN, then its own login), or confirm the release is gone and pass \
         --force",
        order.join(", else ")
    )
}

/// Proof that a fine-grained, user-to-server or unnamed credential sees the
/// draft releases: a release run recorded that its token's listing held its
/// own release while it was a draft, and `live`, the SHA-256 of the token gh
/// holds, is that record's token. A `false` from another token does not
/// veto it. The hashes are compared and never printed.
fn recorded_draft_listing(
    owner: &str,
    repo: &str,
    credential: GhCredential,
    live: Option<&str>,
    recorded: &crate::publish_evidence::DraftListingRecords,
) -> Result<()> {
    let listings = &recorded.listings;
    let same_token = |l: &crate::publish_evidence::DraftListing| {
        l.by.as_ref()
            .is_some_and(|by| live == Some(by.sha256.as_str()))
    };
    if listings.iter().any(|l| same_token(l) && l.held) {
        return Ok(());
    }
    let kind = match credential {
        GhCredential::FineGrained => {
            "is a fine-grained personal access token, whose own repository grant can hide \
             draft releases its user's role shows"
        }
        GhCredential::UserToServer => {
            "is a GitHub App user-to-server token, which sees only what both its user and \
             the App may see"
        }
        GhCredential::Unnamed => {
            "has a prefix anodizer does not know (a GitHub Enterprise Server token or a newer \
             token format), so what it grants cannot be named"
        }
        _ => "could not be named (gh auth token printed no token)",
    };
    let fingerprinted = listings.iter().any(|l| l.by.is_some());
    if live.is_none() && fingerprinted {
        bail!(
            "gh holds no token (GH_TOKEN and GITHUB_TOKEN are unset and gh is not logged in) \
             to compare with the run's draft listing on {owner}/{repo}, so the listing cannot \
             be shown to hold draft releases; {}",
            rollback_token_remedy()
        );
    }
    if !listings.iter().any(same_token) {
        let mut others: Vec<&str> = listings
            .iter()
            .filter_map(|l| l.by.as_ref().map(|by| by.kind.as_str()))
            .collect();
        others.sort_unstable();
        others.dedup();
        if !others.is_empty() {
            bail!(
                "the credential gh holds {kind}, and the run's draft listing on {owner}/{repo} \
                 was proved with a different token ({}), so the listing cannot be shown to hold \
                 draft releases; {}",
                others.join(", "),
                rollback_token_remedy()
            );
        }
    }
    let record = if listings.is_empty() {
        if let Some(other) = recorded.recorded_under.as_deref() {
            bail!(
                "the credential gh holds {kind}, and the release run recorded its draft listing \
                 under {other}, not {owner}/{repo} (the repository was renamed, or the release \
                 went to a repository origin does not name), so the listing cannot be shown to \
                 hold draft releases; run the rollback from a checkout whose origin is {other}, \
                 or confirm the release is gone and pass --force"
            );
        }
        "no release run recorded whether its token's listing held its own draft"
    } else if listings.iter().any(same_token) || listings.iter().all(|l| !l.held) {
        "the release run recorded that its token's listing of the releases did not hold its \
         own draft"
    } else {
        "the release run recorded no token it can compare beside its draft listing (the \
         release ran with an installation, classic or OAuth token, whose hash is not kept, or \
         wrote its record before the token was kept)"
    };
    bail!(
        "the credential gh holds {kind}, and {record} on {owner}/{repo}, so the listing \
         cannot be shown to hold draft releases"
    )
}

/// Proof that the credential gh holds can push: its login's collaborator
/// permission on the repository is `admin`, `maintain` or `write`. A
/// credential with no login passes when the repository answered
/// `permissions.push = true` (`pushes`) and it is named an installation
/// token, by its `ghs_` prefix or by `GET /user` answering "Resource not
/// accessible by integration"; any other 403 proves nothing.
fn collaborator_can_push(
    gh_binary: &Path,
    owner: &str,
    repo: &str,
    pushes: bool,
    credential: GhCredential,
) -> Result<()> {
    let cannot_tell = |why: String| {
        let answered = if pushes {
            "permissions.push = true"
        } else {
            "no permissions"
        };
        anyhow::anyhow!(
            "GET /repos/{owner}/{repo} answered {answered}, and {why}, so the listing \
             cannot be shown to hold draft releases"
        )
    };
    let installation = |e: &anyhow::Error| {
        credential == GhCredential::Installation
            || format!("{e:#}").contains("Resource not accessible by integration")
    };
    let login = match gh_api_get_with_binary(gh_binary, "/user", None) {
        Ok(user) => user
            .get("login")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| cannot_tell("GET /user answered no login".to_string()))?,
        Err(e) if pushes && github_http_status(&e) == Some(403) && installation(&e) => {
            return Ok(());
        }
        Err(e) if github_http_status(&e) == Some(403) && !installation(&e) => {
            return Err(cannot_tell(format!(
                "GET /user answered 403 without naming an installation token (a rate limit \
                 or an SSO enforcement answers 403 too): {e:#}"
            )));
        }
        Err(e) => {
            return Err(cannot_tell(format!(
                "the credential has no user login (an installation token has none): {e:#}"
            )));
        }
    };
    let endpoint = format!("/repos/{owner}/{repo}/collaborators/{login}/permission");
    let answer = gh_api_get_with_binary(gh_binary, &endpoint, None)
        .map_err(|e| cannot_tell(format!("GET {endpoint} failed: {e:#}")))?;
    let role = answer
        .get("role_name")
        .or_else(|| answer.get("permission"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("absent");
    if matches!(role, "admin" | "maintain" | "write") {
        Ok(())
    } else {
        bail!(
            "the credential gh holds cannot push to {owner}/{repo} (GET {endpoint} answered \
             {role}), so its listing would leave out draft releases"
        )
    }
}

/// How long one `gh api` call may take before it is ended with its whole
/// process tree. A call is one request, or one request per page under
/// `--paginate`; five minutes is far past what a listing of a few thousand
/// releases takes, and it bounds `anodizer tag` and `tag rollback`, which take
/// no `--timeout` of their own.
pub const GH_API_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// Run a built `gh api` command under [`GH_API_TIMEOUT`] and return its raw
/// output, a non-zero exit included. A spawn failure reads
/// `failed to spawn gh CLI (<binary>)`, which callers match to fall back.
fn gh_output(cmd: &mut std::process::Command, gh_binary: &Path) -> Result<std::process::Output> {
    cmd.stdin(std::process::Stdio::null());
    let quiet = crate::log::StageLogger::new("gh", crate::log::Verbosity::Quiet);
    crate::run::run_capture_timeout(
        cmd,
        &quiet,
        &format!("gh CLI ({})", crate::path_util::display_path(gh_binary)),
        GH_API_TIMEOUT,
    )
}

/// DELETE a GitHub API endpoint via `gh_binary`.
///
/// Path-taking like [`gh_api_get_with_binary`] so tests can point at a stub
/// binary without mutating `PATH`. Returns `Ok(())` on success; the error
/// message carries the redacted `gh` stderr (including the HTTP status
/// shape, e.g. `HTTP 404`) so callers can classify already-absent targets.
pub fn gh_api_delete_with_binary(
    gh_binary: &Path,
    endpoint: &str,
    token: Option<&str>,
) -> Result<()> {
    let mut cmd = crate::tool_detect::command(gh_binary);
    cmd.args(["api", "-X", "DELETE", endpoint]);
    if let Some(tok) = token {
        cmd.env("GITHUB_TOKEN", tok);
    }
    let output = gh_output(&mut cmd, gh_binary)?;
    if !output.status.success() {
        let stderr_raw = String::from_utf8_lossy(&output.stderr);
        let raw = format!("gh api DELETE {} failed: {}", endpoint, stderr_raw.trim());
        return Err(gh_failure(redact_gh_stderr(&raw, token), &stderr_raw));
    }
    Ok(())
}

/// Cache key for [`COMMIT_LOGIN_CACHE`]: `(owner, repo, author_email)`.
type LoginCacheKey = (String, String, String);

/// Process-wide memo of commit-author login lookups. Failed lookups are
/// cached as `None` so an offline / unauthenticated run costs at most one
/// API attempt per unique author email, even when several CLI entry points
/// render changelogs for many crates in the same invocation.
static COMMIT_LOGIN_CACHE: OnceLock<Mutex<HashMap<LoginCacheKey, Option<String>>>> =
    OnceLock::new();

/// Resolve a commit author's GitHub login from a representative commit SHA
/// via `GET /repos/{owner}/{repo}/commits/{sha}` → `.author.login`.
///
/// Best-effort by design: any failure (no `gh`, no auth, offline, unknown
/// SHA, commit email not linked to a GitHub account) returns `None` with at
/// most a debug-level trace — callers fall back to name-based rendering and
/// must never fail a release pipeline over a missing login.
///
/// Results (including failures) are memoized process-wide per
/// `(owner, repo, email)`, so each unique author email costs one API call
/// per run regardless of how many commits or crates reference it.
pub fn commit_author_login(
    owner: &str,
    repo: &str,
    email: &str,
    sha: &str,
    token: Option<&str>,
) -> Option<String> {
    commit_author_login_with_binary(Path::new("gh"), owner, repo, email, sha, token)
}

/// Path-taking sibling of [`commit_author_login`] so tests can point at a
/// missing or stub binary without mutating `PATH`.
pub fn commit_author_login_with_binary(
    gh_binary: &Path,
    owner: &str,
    repo: &str,
    email: &str,
    sha: &str,
    token: Option<&str>,
) -> Option<String> {
    if owner.is_empty() || repo.is_empty() || email.is_empty() || sha.is_empty() {
        return None;
    }
    let key = (owner.to_string(), repo.to_string(), email.to_string());
    let cache = COMMIT_LOGIN_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    // A poisoned lock only means another thread panicked mid-insert; the map
    // itself is still a valid memo, so recover it here.
    {
        let guard = match cache.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(hit) = guard.get(&key) {
            return hit.clone();
        }
    }
    let endpoint = format!("/repos/{owner}/{repo}/commits/{sha}");
    let resolved = match gh_api_get_with_binary(gh_binary, &endpoint, token) {
        Ok(v) => v
            .pointer("/author/login")
            .and_then(|l| l.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        Err(e) => {
            tracing::debug!(
                "commit_author_login: lookup for {} failed (keeping name-based rendering): {:#}",
                email,
                e
            );
            None
        }
    };
    let mut guard = match cache.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    guard.insert(key, resolved.clone());
    resolved
}

/// The ordered env-var ladder consulted (after any explicit CLI/context
/// value) when resolving a GitHub token: `ANODIZER_GITHUB_TOKEN` is preferred,
/// then `GITHUB_TOKEN`, then `GH_TOKEN` (the `gh` CLI's conventional var, so
/// runners configured only for `gh` still authenticate). This is the single
/// source of truth for the ladder —
/// [`resolve_github_token_with_env`] (the only real reader) consumes it, and
/// the config-aware preflight builds its `EnvAnyOf` lists from it so the
/// validated set cannot drift from the set the resolver actually reads.
pub const GITHUB_TOKEN_ENV_LADDER: &[&str] = &["ANODIZER_GITHUB_TOKEN", "GITHUB_TOKEN", "GH_TOKEN"];

/// The env-var fragment of a "no GitHub token" remediation hint, rendered
/// from [`GITHUB_TOKEN_ENV_LADDER`] in actual resolution-precedence order:
/// `ANODIZER_GITHUB_TOKEN or GITHUB_TOKEN or GH_TOKEN`. Error messages
/// interpolate this
/// (or [`Config::missing_token_hint`](crate::config::Config::missing_token_hint))
/// in place of restating the vars, so a
/// hand-spelled hint can never list the ladder in the wrong order or go
/// stale when a var is added or renamed.
pub fn github_token_env_hint() -> String {
    GITHUB_TOKEN_ENV_LADDER.join(" or ")
}

/// Resolve the GitHub token for API calls through the codebase-standard
/// chain: explicit value (CLI flag / context option) → the
/// [`GITHUB_TOKEN_ENV_LADDER`] (`ANODIZER_GITHUB_TOKEN` → `GITHUB_TOKEN` →
/// `GH_TOKEN`).
/// Empty strings count as absent at every link — GitHub Actions materializes
/// missing secrets as `""`, which must not short-circuit the fallback to the
/// next link.
///
/// `env` is the injectable env source (pass `Context::env_var` or a
/// map-backed closure in tests) so the chain is testable without mutating
/// process env.
pub fn resolve_github_token_with_env(
    explicit: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    let explicit = explicit.and_then(non_blank_token);
    GITHUB_TOKEN_ENV_LADDER.iter().fold(explicit, |acc, var| {
        acc.or_else(|| env(var).as_deref().and_then(non_blank_token))
    })
}

/// A credential value with its surrounding whitespace removed, or `None`
/// when nothing is left.
///
/// Every token source is read through this one function: a rendered config
/// value, a publisher's own variable, the run token and the
/// `ANODIZER_GITHUB_TOKEN` / `GITHUB_TOKEN` / `GH_TOKEN` ladder. A value that
/// is empty or only whitespace counts as unset, so the next source is tried.
/// GitHub Actions passes a missing secret as `""`, and a secret pasted with a
/// trailing newline would otherwise be sent with it.
pub fn non_blank_token(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Render the credential template `raw` for the config field `field` and
/// return it with its surrounding whitespace removed.
///
/// A template that fails to render is an error in every mode, strict or not,
/// so a literal template is never sent as a credential. The error names
/// `field` and the cause of the failure, with every line of the template's
/// own text replaced by `<template>`: a mixed template
/// (`ghp_…{{ Undefined }}`) holds a literal half that must not reach a log
/// line or the run summary.
pub fn render_secret(
    field: &str,
    raw: &str,
    render: &dyn Fn(&str) -> Result<String>,
) -> Result<String> {
    match render(raw) {
        Ok(rendered) => Ok(rendered.trim().to_string()),
        Err(e) => bail!("{field} does not render: {}", secret_render_cause(raw, &e)),
    }
}

/// The root cause of a failed secret render, flattened to one line, without
/// the source excerpt the template engine appends after ` --> ` and with every
/// line of the template's text replaced by `<template>`. The excerpt quotes
/// the PREPROCESSED source (`{{ .X }}` already rewritten to `{{ X }}`), so a
/// text match against the raw template alone misses it, and the render
/// layers quote the template in their context as well.
fn secret_render_cause(raw: &str, err: &anyhow::Error) -> String {
    let cause = err.root_cause().to_string();
    let mut cause = cause.split(" --> ").next().unwrap_or("").to_string();
    for part in std::iter::once(raw)
        .chain(raw.lines())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        cause = cause.replace(part, "<template>");
    }
    cause.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Process-env wrapper of [`resolve_github_token_with_env`] for call sites
/// without a `Context` (e.g. the `bump`/`tag` changelog-sync write path,
/// whose commands expose no `--token` flag).
pub fn resolve_github_token(explicit: Option<&str>) -> Option<String> {
    resolve_github_token_with_env(explicit, &|key| std::env::var(key).ok())
}

/// Redact secrets from `gh` CLI stderr before interpolating into a bail
/// message. `token` is the `GITHUB_TOKEN` value passed to the
/// subprocess; if the user-supplied token leaks (e.g. via a verbose `gh`
/// error that echoes the auth header), it is replaced with `$GITHUB_TOKEN`
/// regardless of whether the value matches the `redact::is_secret_env`
/// heuristics. Also strips inline URL credentials and any other secret
/// env-var values reachable from the parent process env.
fn redact_gh_stderr(stderr: &str, token: Option<&str>) -> String {
    let env: Vec<(String, String)> = std::env::vars().collect();
    redact_gh_stderr_with_env(stderr, token, &env)
}

/// Env-injectable core of [`redact_gh_stderr`]; see
/// [`gh_api_get_with_binary_with_env`] for why a caller would supply a
/// sealed `env` in place of the real process environment.
fn redact_gh_stderr_with_env(
    stderr: &str,
    token: Option<&str>,
    env: &[(String, String)],
) -> String {
    let mut env: Vec<(String, String)> = env.to_vec();
    if let Some(tok) = token
        && !tok.is_empty()
    {
        env.push(("GITHUB_TOKEN".to_string(), tok.to_string()));
    }
    crate::redact::with_env(stderr, &env)
}

/// GET a GitHub API endpoint via the `gh` CLI, with pagination.
///
/// Returns a JSON array of all pages concatenated. The caller is responsible for
/// ensuring that `gh` is installed and authenticated.
pub fn gh_api_get_paginated(endpoint: &str, token: Option<&str>) -> Result<Vec<serde_json::Value>> {
    gh_api_get_paginated_with_binary(Path::new("gh"), endpoint, token)
}

/// Paginated GET via `gh_binary`. Path-taking sibling of
/// [`gh_api_get_paginated`].
pub fn gh_api_get_paginated_with_binary(
    gh_binary: &Path,
    endpoint: &str,
    token: Option<&str>,
) -> Result<Vec<serde_json::Value>> {
    let mut cmd = crate::tool_detect::command(gh_binary);
    cmd.args(["api", "--paginate", endpoint]);
    if let Some(tok) = token {
        cmd.env("GITHUB_TOKEN", tok);
    }
    let output = gh_output(&mut cmd, gh_binary)?;

    if !output.status.success() {
        let stderr_raw = String::from_utf8_lossy(&output.stderr);
        let raw = format!("gh api GET {} failed: {}", endpoint, stderr_raw.trim());
        return Err(gh_failure(redact_gh_stderr(&raw, token), &stderr_raw));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    // `--paginate` prints one JSON document per page back to back
    // (`[…][…]`); a page that does not parse fails the whole read, since a
    // caller proving a release absent must never read a short list.
    let mut all_items = Vec::new();
    for page in serde_json::Deserializer::from_str(&stdout).into_iter::<serde_json::Value>() {
        match page
            .with_context(|| format!("gh api GET {endpoint} printed a page that is not JSON"))?
        {
            serde_json::Value::Array(items) => all_items.extend(items),
            other => all_items.push(other),
        }
    }
    Ok(all_items)
}

/// POST via `gh_binary`. Internal helper consumed by
/// [`create_tag_via_github_api_in`]; takes an explicit binary path so
/// tests can drive the failure path against a missing or stub binary.
fn gh_api_post_with_binary(
    gh_binary: &Path,
    endpoint: &str,
    body: &serde_json::Value,
    log: &crate::log::StageLogger,
) -> Result<serde_json::Value> {
    let body_str = serde_json::to_string(body)?;

    let mut cmd = crate::tool_detect::command(gh_binary);
    cmd.args(["api", "--method", "POST", endpoint, "--input", "-"]);

    // `gh api` may echo a token from the parent env (`GITHUB_TOKEN` /
    // `GH_TOKEN`) on stderr; carry the full process env on a logger clone so
    // the helper's redaction matches the prior `redact_process_env` coverage
    // (broader than this caller's attached env). The "gh CLI" label keeps the
    // spawn-failure string the caller pattern-matches on
    // (`failed to spawn gh CLI`) for its git-fallback decision.
    let redacting_log = log.clone().with_env(std::env::vars().collect::<Vec<_>>());
    let output = crate::run::run_checked_with_stdin_timeout(
        &mut cmd,
        body_str.as_bytes(),
        &redacting_log,
        "gh CLI",
        GH_API_TIMEOUT,
    )?;

    let response: serde_json::Value = serde_json::from_slice(&output.stdout)
        .with_context(|| format!("failed to parse GitHub API response from {}", endpoint))?;
    Ok(response)
}

/// Error shown when a signed tag is requested on the GitHub-API path: the API
/// creates the tag object server-side, out of reach of any local GPG/SSH key, so
/// the request is rejected; downgrading to a silently-unsigned tag is wrong.
/// Shared by the real-run guard and the dry-run preview so the two cannot
/// diverge on wording or on whether the case errors at all.
const SIGN_VIA_API_UNSUPPORTED: &str = "cannot create a signed tag via the GitHub API: the API creates the tag object \
     server-side and cannot apply a local signature (disable git_api_tagging and \
     sign the tag locally)";

/// Cheap, side-effect-free probe of whether `gh_binary` can be spawned at all.
///
/// Runs `<gh> --version` and reports only whether the process launched (exit
/// status is ignored). Used exclusively so the dry-run preview can mirror the
/// real run's branch selection — API path vs local-signing fallback — WITHOUT
/// issuing the real `gh api` tag-creation call.
fn gh_is_available(gh_binary: &Path) -> bool {
    crate::tool_detect::command(gh_binary)
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .recorded_status()
        .is_ok()
}

/// Create a tag via the GitHub API (using the `gh` CLI).
///
/// This avoids the need for local git push access. Requires the `gh` CLI to be
/// installed and authenticated (`gh auth login`). The GitHub API creates a
/// lightweight tag object pointing at the HEAD commit on the default branch.
///
/// Falls back to [`create_and_push_tag_in`] if `gh` is not available.
///
/// `slug` is the resolved repository identity (config override -> remote),
/// supplied by the caller so the API target and the rest of the pipeline agree
/// on one owner/repo; this function does not re-derive its own.
///
/// `cwd` is the repository the tag should be created against (used for the
/// `git rev-parse HEAD` lookup and the local `git tag -a` fallback when
/// `gh_binary` is missing). `slug` is the resolved owner/repo. `gh_binary` is
/// the path to the `gh` CLI; pass `Path::new("gh")` to keep the production
/// PATH-lookup behavior.
#[allow(clippy::too_many_arguments)]
pub fn create_tag_via_github_api_in(
    cwd: &Path,
    gh_binary: &Path,
    slug: &RepoSlug,
    tag: &str,
    message: &str,
    dry_run: bool,
    sign: bool,
    log: &crate::log::StageLogger,
    strict: bool,
) -> Result<()> {
    if dry_run {
        // Only a *signed* request needs to resolve which branch the real run
        // takes — with `gh` present the API path rejects the signature, with
        // `gh` missing the local-signing fallback honors it — so probe (a
        // side-effect-free `gh --version`, never the real `gh api` tag call)
        // ONLY then, letting a `dry_run + sign` request report the same
        // incompatibility the real run would. A non-signed preview never shells
        // out: it reports the configured API-tagging intent uniformly (the real
        // run's common `gh`-present branch), so a push preview contacts nothing.
        if sign {
            if gh_is_available(gh_binary) {
                anyhow::bail!("{}", SIGN_VIA_API_UNSUPPORTED);
            }
            if strict {
                anyhow::bail!("gh CLI not found, cannot create tag via GitHub API (strict mode)");
            }
            log.warn("gh CLI not found, falling back to local git tag + push");
            return create_and_push_tag_in(cwd, tag, message, dry_run, sign, log, strict);
        }
        log.status(&format!(
            "(dry-run) would create tag {} via GitHub API (\"{}\")",
            tag, message
        ));
        return Ok(());
    }

    let owner = slug.owner();
    let repo = slug.name();

    // Get the current HEAD SHA to point the tag at — via the canonical
    // single sha resolver; no private `rev-parse` here.
    let sha = super::get_head_commit_in(cwd)?;

    let tagger_date =
        crate::sde::resolve_now_with_env(&crate::env_source::ProcessEnvSource)?.to_rfc3339();
    let body = serde_json::json!({
        "tag": tag,
        "message": message,
        "object": sha,
        "type": "commit",
        "tagger": {
            "name": git_output_in(cwd, &["config", "user.name"]).unwrap_or_else(|_| "anodizer".to_string()),
            "email": git_output_in(cwd, &["config", "user.email"]).unwrap_or_else(|_| "anodizer@users.noreply.github.com".to_string()),
            "date": tagger_date,
        }
    });

    let tag_endpoint = format!("/repos/{owner}/{repo}/git/tags");
    let response = match gh_api_post_with_binary(gh_binary, &tag_endpoint, &body, log) {
        Ok(resp) => resp,
        Err(e) => {
            if format!("{e:#}").contains("failed to spawn gh CLI") {
                if strict {
                    anyhow::bail!(
                        "gh CLI not found, cannot create tag via GitHub API (strict mode)"
                    );
                }
                log.warn("gh CLI not found, falling back to local git tag + push");
                // Contract: the API path proper rejects `sign == true` (guarded
                // below, before the `gh api` POST); only THIS local fallback can
                // honor signing, because the API-created tag object is issued
                // server-side and cannot carry a local GPG/SSH signature.
                return create_and_push_tag_in(cwd, tag, message, dry_run, sign, log, strict);
            }
            return Err(e);
        }
    };

    // API path proper: `gh` is present and the tag object was issued
    // server-side, where a local GPG/SSH key cannot reach it. A caller that
    // requested a signature here would otherwise get a silently-unsigned tag,
    // so reject. The gh-missing branch above already
    // returned through the local-signing fallback, so this never fires for it.
    if sign {
        anyhow::bail!("{}", SIGN_VIA_API_UNSUPPORTED);
    }

    let tag_sha = response["sha"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("GitHub API response missing 'sha' field"))?;

    let ref_body = serde_json::json!({
        "ref": format!("refs/tags/{}", tag),
        "sha": tag_sha,
    });

    let ref_endpoint = format!("/repos/{owner}/{repo}/git/refs");
    gh_api_post_with_binary(gh_binary, &ref_endpoint, &ref_body, log)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    /// Redact: the token must be replaced with the literal `$GITHUB_TOKEN`
    /// placeholder when it appears verbatim in the stderr output. Catches
    /// the case where `gh` echoes the auth header in a verbose error.
    #[test]
    fn redact_gh_stderr_replaces_token_value() {
        let secret = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        let stderr = format!("HTTP 401: token {secret} is invalid");
        // Sealed `&[]` env: the real process env may carry an unrelated
        // secret-suffixed var whose value collides with a digit in "401",
        // masking it and breaking this exact-output assertion.
        let redacted = redact_gh_stderr_with_env(&stderr, Some(secret), &[]);
        // Exact-output assertion: guards the env-value masking
        // layer — the token is replaced by its `$NAME` placeholder.
        assert_eq!(redacted, "HTTP 401: token $GITHUB_TOKEN is invalid");
    }

    #[test]
    fn redact_gh_stderr_with_no_token_still_strips_url_creds() {
        // Inline URL credentials must be redacted even with no explicit
        // token argument.
        let stderr = "auth failed: https://user:secret-pw@github.com/o/r.git rejected";
        let redacted = redact_gh_stderr_with_env(stderr, None, &[]);
        // Exact-output assertion: guards the inline URL-credential
        // stripping layer — userinfo becomes `<redacted>`.
        assert_eq!(
            redacted,
            "auth failed: https://<redacted>@github.com/o/r.git rejected"
        );
    }

    #[test]
    fn redact_gh_stderr_empty_token_is_noop_on_token_field() {
        // An empty Some("") token must not pollute the env vector with a
        // zero-length value (that would match every position in the string).
        let stderr = "plain error message without credentials";
        let redacted = redact_gh_stderr_with_env(stderr, Some(""), &[]);
        assert_eq!(redacted, stderr);
    }

    /// A missing `gh` binary must degrade to `None` (never an error/panic):
    /// the changelog pipeline keeps name-based rendering. The failure is
    /// memoized, so the second call returns the cached `None` without
    /// re-attempting a spawn.
    #[test]
    fn commit_author_login_missing_binary_degrades_to_none_and_caches() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("nonexistent-gh");
        let first = commit_author_login_with_binary(
            &missing,
            "owner-cal-test",
            "repo-cal-test",
            "a@example.com",
            "0123456789abcdef0123456789abcdef01234567",
            None,
        );
        assert_eq!(first, None, "missing binary must yield None");
        // Cached-failure path: same (owner, repo, email) key short-circuits
        // before any spawn attempt.
        let second = commit_author_login_with_binary(
            &missing,
            "owner-cal-test",
            "repo-cal-test",
            "a@example.com",
            "fedcba9876543210fedcba9876543210fedcba98",
            None,
        );
        assert_eq!(second, None);
    }

    /// Empty inputs short-circuit to `None` without touching the cache or
    /// spawning anything.
    #[test]
    fn commit_author_login_empty_inputs_are_none() {
        let gh = Path::new("gh");
        assert_eq!(
            commit_author_login_with_binary(gh, "", "r", "e", "s", None),
            None
        );
        assert_eq!(
            commit_author_login_with_binary(gh, "o", "", "e", "s", None),
            None
        );
        assert_eq!(
            commit_author_login_with_binary(gh, "o", "r", "", "s", None),
            None
        );
        assert_eq!(
            commit_author_login_with_binary(gh, "o", "r", "e", "", None),
            None
        );
    }

    /// Chain order: explicit beats `ANODIZER_GITHUB_TOKEN` beats
    /// `GITHUB_TOKEN`; empty strings are absent at every link. Uses a
    /// map-backed env closure — no process-env mutation, no network.
    #[test]
    fn resolve_github_token_chain_order_and_empty_filtering() {
        let env_with = |pairs: &[(&str, &str)]| {
            let map: HashMap<String, String> = pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            move |key: &str| map.get(key).cloned()
        };

        let both = env_with(&[
            ("ANODIZER_GITHUB_TOKEN", "anod-tok"),
            ("GITHUB_TOKEN", "gh-tok"),
        ]);
        assert_eq!(
            resolve_github_token_with_env(Some("explicit-tok"), &both),
            Some("explicit-tok".to_string()),
            "explicit token must win over both env vars"
        );
        assert_eq!(
            resolve_github_token_with_env(None, &both),
            Some("anod-tok".to_string()),
            "ANODIZER_GITHUB_TOKEN must win over GITHUB_TOKEN"
        );

        let gh_only = env_with(&[("GITHUB_TOKEN", "gh-tok")]);
        assert_eq!(
            resolve_github_token_with_env(None, &gh_only),
            Some("gh-tok".to_string()),
            "GITHUB_TOKEN alone must resolve (the CI-gap check)"
        );
        assert_eq!(
            resolve_github_token_with_env(Some(""), &gh_only),
            Some("gh-tok".to_string()),
            "empty explicit token must fall through to env"
        );

        let empty_anod = env_with(&[("ANODIZER_GITHUB_TOKEN", ""), ("GITHUB_TOKEN", "gh-tok")]);
        assert_eq!(
            resolve_github_token_with_env(None, &empty_anod),
            Some("gh-tok".to_string()),
            "empty ANODIZER_GITHUB_TOKEN (GHA missing-secret materialization) must not short-circuit"
        );

        let none = env_with(&[]);
        assert_eq!(resolve_github_token_with_env(None, &none), None);
        assert_eq!(resolve_github_token_with_env(Some(""), &none), None);
    }

    /// `gh_api_get_with_binary` must return a user-actionable spawn
    /// failure when the binary path doesn't exist on disk.
    ///
    /// Drives the function with a temp-dir-relative path that points to
    /// nothing, asserting the error mentions "spawn gh" so the operator
    /// can correlate it with their missing-`gh` install state.
    #[test]
    fn gh_api_get_with_binary_bails_when_binary_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("nonexistent-gh");
        let err = gh_api_get_with_binary(&missing, "/repos/x/y", None)
            .expect_err("missing binary must error");
        let msg = err.to_string();
        assert!(
            msg.contains("spawn gh") || msg.contains(&missing.display().to_string()),
            "expected actionable error mentioning spawn gh or the binary path, got: {msg}"
        );
    }

    /// Same guarantee for the paginated sibling.
    #[test]
    fn gh_api_get_paginated_with_binary_bails_when_binary_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("nonexistent-gh");
        let err = gh_api_get_paginated_with_binary(&missing, "/repos/x/y", None)
            .expect_err("missing binary must error");
        let msg = err.to_string();
        assert!(
            msg.contains("spawn gh") || msg.contains(&missing.display().to_string()),
            "expected actionable error mentioning spawn gh or the binary path, got: {msg}"
        );
    }

    /// `create_tag_via_github_api_in` with `strict=true` must error
    /// when `cwd` is not a git repo — the HEAD-sha resolver
    /// (`get_head_commit_in`) drives `git rev-parse HEAD` and fails there.
    ///
    /// Skips when `git` isn't on PATH (mirrors `tool_on_path` patterns
    /// elsewhere in the suite).
    #[test]
    fn create_tag_via_github_api_in_bails_when_not_a_git_repo() {
        // spawn-retry-ok: this is a git *availability* probe — an Err means git
        // is absent (skip the test via the success() guard) and no transient
        // spawn-init failure to retry; routing it through the panicking helper
        // would crash on a git-less host that should skip.
        if !Command::new("git")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
        {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let log = crate::log::StageLogger::new("test", crate::log::Verbosity::Quiet);
        let slug = RepoSlug::for_test("owner", "repo");
        let err = create_tag_via_github_api_in(
            tmp.path(),
            Path::new("gh"),
            &slug,
            "v1.0.0",
            "msg",
            false,
            false,
            &log,
            true,
        )
        .expect_err("non-git cwd must error");
        let msg = err.to_string();
        assert!(
            msg.contains("git") || msg.contains("remote"),
            "expected error to mention git or remote, got: {msg}"
        );
    }

    /// Dry-run short-circuit must also fire on the cwd-injectable entry
    /// point — covers the new branch without re-hitting the inner
    /// detection codepath.
    #[test]
    fn create_tag_via_github_api_in_dry_run_short_circuits() {
        let tmp = tempfile::tempdir().unwrap();
        let log = crate::log::StageLogger::new("test", crate::log::Verbosity::Quiet);
        let slug = RepoSlug::for_test("owner", "repo");
        let result = create_tag_via_github_api_in(
            tmp.path(),
            Path::new("gh"),
            &slug,
            "v1.0.0",
            "msg",
            true,
            false,
            &log,
            false,
        );
        assert!(result.is_ok(), "dry-run must succeed: {result:?}");
    }

    /// With `gh` present, a `dry_run + sign` request on the API path must
    /// be REJECTED — mirroring the real run's post-POST sign guard — so the
    /// preview never masks the sign incompatibility. A spawnable stub `gh`
    /// makes `gh_is_available` true without any real API call being reached
    /// (the bail fires in the dry-run block first).
    #[cfg(unix)]
    #[test]
    fn create_tag_via_github_api_in_dry_run_sign_rejected_when_gh_present() {
        let tmp = tempfile::tempdir().unwrap();
        let gh = tmp.path().join("gh");
        crate::test_helpers::fake_tool::write_executable_script(
            &gh,
            "#!/bin/sh\necho 'gh version 2.0.0'\n",
        );
        let log = crate::log::StageLogger::new("test", crate::log::Verbosity::Quiet);
        let slug = RepoSlug::for_test("owner", "repo");
        let err = create_tag_via_github_api_in(
            tmp.path(),
            &gh,
            &slug,
            "v1.0.0",
            "msg",
            true, // dry_run
            true, // sign
            &log,
            false,
        )
        .expect_err("dry-run + sign on the API path must be rejected");
        assert!(
            err.to_string().contains("signed tag via the GitHub API"),
            "dry-run rejection must match the real-run guard message, got: {err}"
        );
    }

    /// Companion: with `gh` ABSENT, `dry_run + sign` must NOT be rejected —
    /// the real run would take the local-signing fallback, so the preview must
    /// mirror that (it previews `create_and_push_tag_in` in dry-run, which can
    /// sign locally) and return Ok; the API-path guard does not apply.
    #[test]
    fn create_tag_via_github_api_in_dry_run_sign_gh_missing_previews_local() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("nonexistent-gh");
        let log = crate::log::StageLogger::new("test", crate::log::Verbosity::Quiet);
        let slug = RepoSlug::for_test("owner", "repo");
        let result = create_tag_via_github_api_in(
            tmp.path(),
            &missing,
            &slug,
            "v1.0.0",
            "msg",
            true, // dry_run
            true, // sign
            &log,
            false,
        );
        assert!(
            result.is_ok(),
            "gh-missing dry-run + sign must preview the local fallback: {result:?}"
        );
    }

    #[test]
    fn a_failed_gh_call_carries_the_status_gh_named_and_nothing_else() {
        let dir = crate::test_helpers::fake_tool::FakeToolDir::new();
        let gh = dir.tool_path("gh");
        for (stderr, status) in [
            ("gh: Not Found (HTTP 404)\n", Some(404)),
            ("gh: Gone (HTTP 410)\n", Some(410)),
            ("gh: Forbidden (HTTP 403)\n", Some(403)),
            (
                "could not resolve host api.github.com (HTTP 404 mirror)\n",
                None,
            ),
            ("error connecting to api.github.com\n", None),
        ] {
            dir.tool("gh").stderr(stderr).exit(1).install();
            let get =
                gh_api_get_with_binary(&gh, "/repos/acme/widget-404/releases", None).unwrap_err();
            assert_eq!(github_http_status(&get), status, "GET, stderr {stderr:?}");
            let delete = gh_api_delete_with_binary(&gh, "/repos/acme/widget-404/releases/1", None)
                .unwrap_err();
            assert_eq!(
                github_http_status(&delete),
                status,
                "DELETE, stderr {stderr:?}"
            );
            let page =
                gh_api_get_paginated_with_binary(&gh, "/repos/acme/widget-404/releases", None)
                    .unwrap_err();
            assert_eq!(
                github_http_status(&page),
                status,
                "paginated, stderr {stderr:?}"
            );
        }
        assert_eq!(gh_stderr_status("gh: Not Found (HTTP 404)"), Some(404));
        assert_eq!(gh_stderr_status("(HTTP 404)\nnetwork down"), None);
        assert_eq!(gh_stderr_status("gh: x (HTTP 4040)"), None);
    }

    /// gh's `--paginate` output for `count` releases, 100 to a page, each
    /// page one JSON array printed after the last; every body holds a `]`.
    #[cfg(unix)]
    fn paginated_releases(count: u64) -> String {
        let all: Vec<serde_json::Value> = (1..=count)
            .map(|id| serde_json::json!({"id": id, "tag_name": format!("v0.{id}.0"), "body": "see [notes]"}))
            .collect();
        all.chunks(100)
            .map(|page| serde_json::to_string(page).expect("page"))
            .collect()
    }

    /// A gh that answers the repository lookup with `push` and lists
    /// `pages` to `--paginate` (the first page alone otherwise).
    #[cfg(unix)]
    fn release_listing_gh(
        dir: &crate::test_helpers::fake_tool::FakeToolDir,
        push: &str,
        pages: &str,
    ) {
        release_listing_gh_with(
            dir,
            push,
            pages,
            "printf '%s' '{\"login\":\"octo\"}'",
            r#"{"permission":"write","role_name":"write"}"#,
        );
    }

    /// [`release_listing_gh`] whose repository answer may carry no
    /// `permissions` (`push` = `absent`), with the `GET /user` answer given as
    /// shell and the collaborator permission answer as JSON.
    #[cfg(unix)]
    fn release_listing_gh_with(
        dir: &crate::test_helpers::fake_tool::FakeToolDir,
        push: &str,
        pages: &str,
        user: &str,
        collaborator: &str,
    ) {
        release_listing_gh_as(
            dir,
            push,
            pages,
            user,
            collaborator,
            "printf '%s\\n' ghp_classic",
        );
    }

    /// [`release_listing_gh_with`] whose `gh auth token` answers as the given
    /// shell.
    #[cfg(unix)]
    fn release_listing_gh_as(
        dir: &crate::test_helpers::fake_tool::FakeToolDir,
        push: &str,
        pages: &str,
        user: &str,
        collaborator: &str,
        token: &str,
    ) {
        let pages_file = dir.bin_dir().join("pages.json");
        std::fs::write(&pages_file, pages).expect("pages");
        let first_file = dir.bin_dir().join("first.json");
        let first = serde_json::Deserializer::from_str(pages)
            .into_iter::<serde_json::Value>()
            .next()
            .map_or_else(|| "[]".to_string(), |p| p.expect("page").to_string());
        std::fs::write(&first_file, first).expect("first page");
        dir.tool("gh")
            .script(format!(
                r#"case "$*" in
  'auth token') {token};;
  *--paginate*) cat '{pages}';;
  *releases*) cat '{first}';;
  *collaborators*) printf '%s' '{collaborator}';;
  */user) {user};;
  *) printf '%s' '{repository}';;
esac"#,
                collaborator = collaborator,
                user = user,
                token = token,
                repository = if push == "absent" {
                    "{\"name\":\"widget\"}".to_string()
                } else {
                    format!("{{\"permissions\":{push}}}")
                },
                pages = pages_file.display(),
                first = first_file.display(),
            ))
            .install();
    }

    #[cfg(unix)]
    #[test]
    fn the_release_listing_reads_every_page_and_only_for_a_credential_that_can_push() {
        let dir = crate::test_helpers::fake_tool::FakeToolDir::new();
        let gh = dir.tool_path("gh");
        release_listing_gh(&dir, r#"{"push":true}"#, &paginated_releases(150));
        let listed =
            gh_list_releases_with_binary(&gh, "acme", "widget", &Default::default()).unwrap();
        assert_eq!(listed.len(), 150, "both pages: {listed:?}");
        assert_eq!(
            listed[149],
            (150, "v0.150.0".to_string()),
            "the second page's last"
        );
        let calls = dir.calls("gh");
        assert_eq!(
            calls,
            vec![
                vec!["auth".to_string(), "token".to_string()],
                vec!["api".to_string(), "/repos/acme/widget".to_string()],
                vec!["api".to_string(), "/user".to_string()],
                vec![
                    "api".to_string(),
                    "/repos/acme/widget/collaborators/octo/permission".to_string()
                ],
                vec![
                    "api".to_string(),
                    "--paginate".to_string(),
                    "/repos/acme/widget/releases?per_page=100".to_string()
                ],
            ]
        );

        for push in [r#"{"push":false}"#, r#"{"pull":true}"#] {
            release_listing_gh(&dir, push, &paginated_releases(3));
            let err = gh_list_releases_with_binary(&gh, "acme", "widget", &Default::default())
                .unwrap_err();
            assert!(
                format!("{err:#}").contains(
                    "the credential gh holds cannot push to acme/widget (GET /repos/acme/widget answered permissions.push = "
                ),
                "{push}: {err:#}"
            );
        }

        release_listing_gh(
            &dir,
            r#"{"push":true}"#,
            "[{\"id\":1,\"tag_name\":\"v1\"}][{\"id\":",
        );
        let err =
            gh_list_releases_with_binary(&gh, "acme", "widget", &Default::default()).unwrap_err();
        assert!(
            format!("{err:#}").contains("printed a page that is not JSON"),
            "a broken page fails the read: {err:#}"
        );

        dir.tool("gh")
            .stderr("gh: Not Found (HTTP 404)\n")
            .exit(1)
            .install();
        let err =
            gh_list_releases_with_binary(&gh, "acme", "widget", &Default::default()).unwrap_err();
        assert_eq!(github_http_status(&err), Some(404));
    }

    #[cfg(unix)]
    #[test]
    fn a_repository_answer_without_permissions_is_proven_by_the_collaborator_permission() {
        let dir = crate::test_helpers::fake_tool::FakeToolDir::new();
        let gh = dir.tool_path("gh");
        let user = "printf '%s' '{\"login\":\"octo\"}'";
        for role in ["admin", "maintain", "write"] {
            release_listing_gh_with(
                &dir,
                "absent",
                &paginated_releases(2),
                user,
                &format!("{{\"permission\":\"write\",\"role_name\":\"{role}\"}}"),
            );
            let listed = gh_list_releases_with_binary(&gh, "acme", "widget", &Default::default())
                .unwrap_or_else(|e| panic!("{role}: {e:#}"));
            assert_eq!(listed.len(), 2, "{role}");
        }
        release_listing_gh_with(
            &dir,
            "absent",
            &paginated_releases(2),
            user,
            r#"{"permission":"read","role_name":"triage"}"#,
        );
        let err =
            gh_list_releases_with_binary(&gh, "acme", "widget", &Default::default()).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "the credential gh holds cannot push to acme/widget (GET \
             /repos/acme/widget/collaborators/octo/permission answered triage), so its listing \
             would leave out draft releases"
        );
        let dir = crate::test_helpers::fake_tool::FakeToolDir::new();
        let gh = dir.tool_path("gh");
        release_listing_gh_with(
            &dir,
            "absent",
            &paginated_releases(2),
            "printf '%s\\n' 'gh: Resource not accessible by integration (HTTP 403)' >&2; exit 1",
            "{}",
        );
        let err = format!(
            "{:#}",
            gh_list_releases_with_binary(&gh, "acme", "widget", &Default::default()).unwrap_err()
        );
        assert!(
            err.starts_with(
                "GET /repos/acme/widget answered no permissions, and the credential has no user \
                 login (an installation token has none): "
            ) && err.ends_with(", so the listing cannot be shown to hold draft releases"),
            "{err}"
        );
        assert!(
            !dir.calls("gh")
                .iter()
                .any(|c| c.iter().any(|a| a.contains("releases"))),
            "no listing is read for an unproven credential"
        );
    }

    /// `permissions.push = true` from a credential with a user login is
    /// proof only beside a collaborator role that can push; for an
    /// installation token, whose `GET /user` answers 403, it is the proof.
    #[cfg(unix)]
    #[test]
    fn a_push_permission_is_proof_only_beside_the_logins_role_or_for_an_installation_token() {
        let user = "printf '%s' '{\"login\":\"octo\"}'";
        let installation =
            "printf '%s\\n' 'gh: Resource not accessible by integration (HTTP 403)' >&2; exit 1";
        for (user_answer, collaborator, listed, said) in [
            (
                user,
                r#"{"permission":"write","role_name":"write"}"#,
                true,
                "",
            ),
            (
                user,
                r#"{"permission":"read","role_name":"read"}"#,
                false,
                "the credential gh holds cannot push to acme/widget (GET \
                 /repos/acme/widget/collaborators/octo/permission answered read), so its listing \
                 would leave out draft releases",
            ),
            (installation, "{}", true, ""),
            (
                "printf '%s\\n' 'gh: Bad credentials (HTTP 401)' >&2; exit 1",
                "{}",
                false,
                "GET /repos/acme/widget answered permissions.push = true, and the credential has \
                 no user login (an installation token has none): ",
            ),
        ] {
            let dir = crate::test_helpers::fake_tool::FakeToolDir::new();
            let gh = dir.tool_path("gh");
            release_listing_gh_with(
                &dir,
                r#"{"push":true}"#,
                &paginated_releases(2),
                user_answer,
                collaborator,
            );
            let got = gh_list_releases_with_binary(&gh, "acme", "widget", &Default::default());
            if listed {
                assert_eq!(got.expect(user_answer).len(), 2, "{user_answer}");
            } else {
                let err = format!("{:#}", got.unwrap_err());
                assert!(err.starts_with(said), "{user_answer}: {err}");
                assert!(
                    !dir.calls("gh")
                        .iter()
                        .any(|c| c.iter().any(|a| a.contains("releases"))),
                    "no listing is read for an unproven credential"
                );
            }
        }
    }

    /// An installation token is named by its `ghs_` prefix or by GitHub's
    /// "Resource not accessible by integration"; a bare 403, a rate limit
    /// and an SSO enforcement prove nothing, whatever `permissions.push`
    /// says.
    #[cfg(unix)]
    #[test]
    fn an_installation_token_is_named_by_its_prefix_or_message_never_by_a_bare_403() {
        let refused = |line: &str| format!("printf '%s\\n' '{line}' >&2; exit 1");
        let ghs = "printf '%s\\n' ghs_installation";
        let ghp = "printf '%s\\n' ghp_classic";
        let unnamed = "exit 1";
        for (token, user, listed) in [
            (ghs, refused("gh: Forbidden (HTTP 403)"), true),
            (
                ghp,
                refused("gh: Resource not accessible by integration (HTTP 403)"),
                true,
            ),
            (ghp, refused("gh: Forbidden (HTTP 403)"), false),
            (
                ghp,
                refused("gh: API rate limit exceeded for user ID 1. (HTTP 403)"),
                false,
            ),
            (
                ghp,
                refused(
                    "gh: Resource protected by organization SAML enforcement. You must grant \
                     your Personal Access token access to this organization. (HTTP 403)",
                ),
                false,
            ),
            (unnamed, refused("gh: Forbidden (HTTP 403)"), false),
        ] {
            let dir = crate::test_helpers::fake_tool::FakeToolDir::new();
            let gh = dir.tool_path("gh");
            release_listing_gh_as(
                &dir,
                r#"{"push":true}"#,
                &paginated_releases(2),
                &user,
                "{}",
                token,
            );
            let got = gh_list_releases_with_binary(&gh, "acme", "widget", &Default::default());
            if listed {
                assert_eq!(got.expect(&user).len(), 2, "{token} {user}");
                continue;
            }
            let err = format!("{:#}", got.unwrap_err());
            assert!(
                err.starts_with(
                    "GET /repos/acme/widget answered permissions.push = true, and GET /user \
                     answered 403 without naming an installation token (a rate limit or an SSO \
                     enforcement answers 403 too): gh api GET /user failed: "
                ) && err.ends_with(", so the listing cannot be shown to hold draft releases"),
                "{token} {user}: {err}"
            );
            assert!(
                !dir.calls("gh")
                    .iter()
                    .any(|c| c.iter().any(|a| a.contains("releases"))),
                "no listing is read for an unproven credential"
            );
        }
    }

    /// The refusals for a draft listing proved with another token, for a gh
    /// that holds no token, and for a record made under another repository
    /// are the lines the GitHub Releases page quotes, and name neither hash.
    #[cfg(unix)]
    #[test]
    fn the_draft_listing_refusals_quoted_on_the_github_page_are_what_the_listing_prints() {
        use crate::publish_evidence::{DraftListing, DraftListingRecords};
        let page = crate::test_helpers::docs_pages::read_docs_page("publish/github.md");
        let other = DraftListing {
            held: true,
            by: Some(credential_fingerprint("github_pat_other")),
        };
        for (token, recorded, quoted_by) in [
            (
                "printf '%s\\n' github_pat_fine",
                DraftListingRecords::from(Some(other.clone())),
                "different token",
            ),
            (
                "exit 1",
                DraftListingRecords::from(Some(other.clone())),
                "gh holds no token (GH_TOKEN",
            ),
            (
                "printf '%s\\n' github_pat_fine",
                DraftListingRecords {
                    listings: Vec::new(),
                    recorded_under: Some("acme/old-widget".to_string()),
                },
                "recorded its draft listing under",
            ),
        ] {
            let dir = crate::test_helpers::fake_tool::FakeToolDir::new();
            let gh = dir.tool_path("gh");
            release_listing_gh_as(
                &dir,
                r#"{"push":true}"#,
                r#"[{"id":1,"tag_name":"v1.0.0"}]"#,
                "printf '%s' '{\"login\":\"octo\"}'",
                r#"{"permission":"write","role_name":"write"}"#,
                token,
            );
            let got = gh_list_releases_with_binary(&gh, "acme", "widget", &recorded)
                .map(|_| ())
                .map_err(|e| format!("{e:#}"))
                .expect_err("the record proves nothing for this token");
            let quoted = page
                .lines()
                .find(|l| l.contains(quoted_by) && !l.starts_with('|'))
                .unwrap_or_else(|| panic!("the page quotes the {quoted_by} refusal"));
            assert_eq!(got, quoted);
            assert!(!got.contains(&other.by.as_ref().unwrap().sha256));
            assert!(!got.contains(&credential_fingerprint("github_pat_fine").sha256));
        }
    }

    /// The remedy names the token order the release takes, item for item
    /// from [`REPOSITORY_TOKEN_ORDER`], and the order gh reads.
    #[test]
    fn the_rollback_token_remedy_names_the_release_token_order() {
        let order: Vec<String> = super::REPOSITORY_TOKEN_ORDER
            .iter()
            .map(|item| item.replace('`', ""))
            .collect();
        let remedy = rollback_token_remedy();
        assert!(
            remedy.contains(&format!(
                "(the release took {}; gh reads GH_TOKEN, then GITHUB_TOKEN, then its own login)",
                order.join(", else ")
            )),
            "{remedy}"
        );
        let run_token =
            super::GITHUB_TOKEN_ENV_LADDER
                .join("`, `")
                .replacen("`, `GH", "` and `GH", 1);
        assert!(
            super::REPOSITORY_TOKEN_ORDER[2].contains(&format!("`--token`, then `{run_token}`")),
            "the run token's order is the env ladder"
        );
    }

    /// The GitHub Releases page names every credential kind the code tells
    /// apart, one table row each in [`GhCredential::ALL`] order, naming the
    /// kind's prefixes, and each row's proof is the record exactly for the
    /// kinds proved by their draft listing.
    #[test]
    fn the_credential_table_on_the_github_page_is_the_kinds_the_code_names() {
        let page = crate::test_helpers::docs_pages::read_docs_page("publish/github.md");
        let rows: Vec<&str> = page
            .lines()
            .skip_while(|l| {
                !l.starts_with("| Credential | Proof that its listing holds the drafts |")
            })
            .skip(2)
            .take_while(|l| l.starts_with('|'))
            .collect();
        assert_eq!(rows.len(), GhCredential::ALL.len(), "{rows:#?}");
        for (row, kind) in rows.iter().zip(GhCredential::ALL) {
            for prefix in kind.prefixes() {
                assert!(row.contains(&format!("`{prefix}`")), "{kind:?}: {row}");
            }
            let proof = row.rsplit('|').nth(1).expect("a proof cell");
            assert_eq!(
                proof.contains("record"),
                kind.proved_by_its_draft_listing(),
                "{kind:?}: {row}"
            );
        }
        assert!(
            page.split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .contains("An installation token expires within an hour"),
            "the page states how long an installation token lasts"
        );
    }

    /// Only the kinds whose rollback reads the record keep a fingerprint: an
    /// installation token expires with its job and a classic token is
    /// proved by its role.
    #[test]
    fn a_fingerprint_is_kept_only_for_the_kinds_whose_rollback_reads_it() {
        for (token, kept) in [
            ("github_pat_fine", true),
            ("ghu_user", true),
            ("ghs_actions", false),
            ("ghp_classic", false),
            ("gho_oauth", false),
            ("0123456789abcdef0123456789abcdef01234567", false),
            ("ghe_enterprise_or_newer", true),
            ("plain-token-of-no-prefix", true),
        ] {
            assert_eq!(
                draft_listing_fingerprint(token),
                kept.then(|| credential_fingerprint(token)),
                "{token}"
            );
        }
    }

    /// A fine-grained personal access token, a GitHub App user-to-server
    /// token and a token gh cannot name can push by role and still be
    /// granted no draft: their listing is proof only when a release run
    /// recorded that its token's listing held its own draft and gh holds
    /// that same token (its SHA-256 is the recorded one). A `false` or a
    /// `true` from another token beside it does not change that. A record of
    /// another token, a record naming no token, a recorded `false`, no
    /// record, a gh holding no token and a record made under another
    /// repository leave it unproven; neither hash is printed. No release is
    /// read back by id (after the delete it answers 404 whatever the token
    /// sees), and a classic token needs no record.
    #[cfg(unix)]
    #[test]
    fn a_scoped_token_is_proof_only_when_the_run_recorded_its_listing_held_the_draft() {
        use crate::publish_evidence::{DraftListing, DraftListingRecords};
        let user = "printf '%s' '{\"login\":\"octo\"}'";
        let write = r#"{"permission":"write","role_name":"write"}"#;
        let fine = "printf '%s\\n' github_pat_fine";
        let app_user = "printf '%s\\n' ghu_user_to_server";
        let unnamed = "exit 1";
        let classic = "printf '%s\\n' ghp_classic";
        let pages = r#"[{"id":1,"tag_name":"v1.0.0"},{"id":3,"tag_name":"v2.0.0","draft":true}]"#;
        let refused = |kind: &str, record: &str| {
            format!(
                "the credential gh holds {kind}, and {record} on acme/widget, so the listing \
                 cannot be shown to hold draft releases"
            )
        };
        let another = |kind: &str, by: &str| {
            format!(
                "the credential gh holds {kind}, and the run's draft listing on acme/widget \
                 was proved with a different token ({by}), so the listing cannot be shown to \
                 hold draft releases; {}",
                rollback_token_remedy()
            )
        };
        let no_live_token = format!(
            "gh holds no token (GH_TOKEN and GITHUB_TOKEN are unset and gh is not logged in) to \
             compare with the run's draft listing on acme/widget, so the listing cannot be shown \
             to hold draft releases; {}",
            rollback_token_remedy()
        );
        let elsewhere = |kind: &str| {
            format!(
                "the credential gh holds {kind}, and the release run recorded its draft listing \
                 under acme/old-widget, not acme/widget (the repository was renamed, or the \
                 release went to a repository origin does not name), so the listing cannot be \
                 shown to hold draft releases; run the rollback from a checkout whose origin is \
                 acme/old-widget, or confirm the release is gone and pass --force"
            )
        };
        let fine_kind = "is a fine-grained personal access token, whose own repository grant \
                         can hide draft releases its user's role shows";
        let app_kind = "is a GitHub App user-to-server token, which sees only what both its \
                        user and the App may see";
        let unnamed_kind = "could not be named (gh auth token printed no token)";
        let said_no = "the release run recorded that its token's listing of the releases did \
                       not hold its own draft";
        let no_record = "no release run recorded whether its token's listing held its own draft";
        let no_token = "the release run recorded no token it can compare beside its draft \
                        listing (the release ran with an installation, classic or OAuth token, \
                        whose hash is not kept, or wrote its record before the token was kept)";
        let prefixless = "printf '%s\\n' ghe_enterprise";
        let prefixless_kind = "has a prefix anodizer does not know (a GitHub Enterprise Server \
                               token or a newer token format), so what it grants cannot be named";
        let rec = |held: bool, token: Option<&str>| DraftListing {
            held,
            by: token.map(credential_fingerprint),
        };
        let of = |listings: Vec<DraftListing>| DraftListingRecords {
            listings,
            recorded_under: None,
        };
        let one = |held: bool, token: &str| of(vec![rec(held, Some(token))]);
        let unnamed_by = of(vec![rec(true, None)]);
        let renamed = DraftListingRecords {
            listings: Vec::new(),
            recorded_under: Some("acme/old-widget".to_string()),
        };
        let pat = "fine-grained personal access token";
        let app = "GitHub App user-to-server token";
        for (token, recorded, outcome) in [
            (fine, one(true, "github_pat_fine"), Ok(2)),
            (
                fine,
                one(true, "github_pat_other"),
                Err(another(fine_kind, pat)),
            ),
            (
                fine,
                one(true, "ghs_actions"),
                Err(another(fine_kind, "installation token")),
            ),
            (fine, unnamed_by.clone(), Err(refused(fine_kind, no_token))),
            (
                fine,
                one(false, "github_pat_fine"),
                Err(refused(fine_kind, said_no)),
            ),
            (fine, of(Vec::new()), Err(refused(fine_kind, no_record))),
            (fine, renamed.clone(), Err(elsewhere(fine_kind))),
            // A rotated token: the first run's record, `true` or `false`,
            // neither proves nor vetoes the re-run's own.
            (
                fine,
                of(vec![
                    rec(true, Some("github_pat_old")),
                    rec(true, Some("github_pat_fine")),
                ]),
                Ok(2),
            ),
            (
                fine,
                of(vec![
                    rec(false, Some("github_pat_old")),
                    rec(true, Some("github_pat_fine")),
                ]),
                Ok(2),
            ),
            (
                fine,
                of(vec![
                    rec(true, Some("github_pat_old")),
                    rec(false, Some("github_pat_fine")),
                ]),
                Err(refused(fine_kind, said_no)),
            ),
            (
                fine,
                of(vec![rec(true, None), rec(true, Some("github_pat_fine"))]),
                Ok(2),
            ),
            (app_user, one(true, "ghu_user_to_server"), Ok(2)),
            (
                app_user,
                one(true, "ghu_other"),
                Err(another(app_kind, app)),
            ),
            (
                app_user,
                unnamed_by.clone(),
                Err(refused(app_kind, no_token)),
            ),
            (
                app_user,
                one(false, "ghu_user_to_server"),
                Err(refused(app_kind, said_no)),
            ),
            (app_user, of(Vec::new()), Err(refused(app_kind, no_record))),
            (app_user, renamed.clone(), Err(elsewhere(app_kind))),
            (
                unnamed,
                one(true, "github_pat_fine"),
                Err(no_live_token.clone()),
            ),
            (
                unnamed,
                unnamed_by.clone(),
                Err(refused(unnamed_kind, no_token)),
            ),
            (
                unnamed,
                of(Vec::new()),
                Err(refused(unnamed_kind, no_record)),
            ),
            (prefixless, one(true, "ghe_enterprise"), Ok(2)),
            (
                prefixless,
                one(true, "ghe_other"),
                Err(another(prefixless_kind, "token of no known kind")),
            ),
            (
                prefixless,
                unnamed_by.clone(),
                Err(refused(prefixless_kind, no_token)),
            ),
            (
                prefixless,
                of(Vec::new()),
                Err(refused(prefixless_kind, no_record)),
            ),
            (classic, of(Vec::new()), Ok(2)),
            (classic, one(false, "github_pat_fine"), Ok(2)),
        ] {
            let dir = crate::test_helpers::fake_tool::FakeToolDir::new();
            let gh = dir.tool_path("gh");
            release_listing_gh_as(&dir, r#"{"push":true}"#, pages, user, write, token);
            let got = gh_list_releases_with_binary(&gh, "acme", "widget", &recorded)
                .map(|listed| listed.len())
                .map_err(|e| format!("{e:#}"));
            if let Err(err) = &got {
                for by in recorded.listings.iter().filter_map(|r| r.by.as_ref()) {
                    assert!(
                        !err.contains(&by.sha256),
                        "the fingerprint is never printed: {err}"
                    );
                }
            }
            assert_eq!(got, outcome, "{token} {recorded:?}");
            assert!(
                !dir.calls("gh").iter().any(|c| c
                    .last()
                    .is_some_and(|a| a.starts_with("/repos/acme/widget/releases/"))),
                "no release is read back by id: {token} {recorded:?}"
            );
        }
    }
}
