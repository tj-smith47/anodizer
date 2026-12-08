//! Live pre-publish probes shared by the publishers whose
//! [`Publisher::preflight`](anodizer_core::Publisher::preflight) gate needs a
//! real network check rather than the presence-only
//! [`requirements()`](anodizer_core::Publisher::requirements) declaration.
//!
//! Two probe families live here:
//!
//! * [`probe_token_auth`] — a `whoami`-style authenticated GET that proves a
//!   registry token is accepted (not merely present). Consumed by the
//!   irreversible cargo / npm publishers, whose token slot is a one-way door.
//! * [`github_repo_check`] / [`github_repo_config_check`] — a
//!   `GET /repos/{owner}/{repo}` probe that proves the target index/fork repo
//!   exists and the resolved token can push to it. Shared by every
//!   GitHub-repo-backed publisher (homebrew, scoop, nix, krew, winget).
//!
//! [`probe_version_published`] backs the npm duplicate-version warning — npm
//! has no companion state-query checker, so this is its only duplicate guard.
//!
//! On an indeterminate outcome (5xx / rate-limit / unexpected status — the
//! probe reached the host but got no verdict) every probe degrades to
//! [`PreflightCheck::Warning`]: a transient network blip must be reported but must
//! not abort a release that would otherwise succeed. Under strict preflight
//! (the global `--strict`, or `preflight.strict: true`) those indeterminate
//! outcomes are promoted to [`PreflightCheck::Blocker`] (fail-closed);
//! definitive failures keep their required→Blocker / optional→Warning
//! severity either way.

use std::time::Duration;

use anodizer_core::PreflightCheck;
use anodizer_core::context::Context;
use anodizer_core::git::GithubRepoProbe;
use anodizer_core::http::blocking_client;
use anodizer_core::redact::redact_bearer_tokens;

use anodizer_core::retry::{
    RetryLog, RetryPolicy, SuccessClass, http_status, retry_http_blocking_best_effort_deadline,
};

/// Per-probe HTTP timeout. Generous enough to tolerate a cold TLS handshake to
/// crates.io / npm / the GitHub API, short enough that a wedged endpoint cannot
/// stall the pre-publish gate indefinitely.
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// Combine two outcomes keeping the most severe: `Blocker` > `Warning` >
/// `Pass`. The first-seen message wins within a severity so the operator sees
/// a stable, deterministic line rather than whichever target iterated last.
pub(crate) fn merge(acc: PreflightCheck, next: PreflightCheck) -> PreflightCheck {
    acc.merge(next)
}

/// Outcome of an authenticated token probe against a registry `whoami`.
pub(crate) enum TokenAuth {
    /// The registry accepted the credential (2xx).
    Valid,
    /// The registry rejected the credential (401/403) — a hard prerequisite
    /// the publisher cannot satisfy at publish time.
    Invalid,
    /// The probe could not reach a verdict (transport failure, 5xx, or an
    /// unexpected status). Carries a redacted reason for the warn line.
    Indeterminate(String),
}

/// Probe an authenticated `whoami`-style endpoint to prove `authorization` is
/// accepted by the registry.
///
/// * 2xx ⇒ [`TokenAuth::Valid`]
/// * 401 / 403 whose body matches an `authenticated_denials` marker ⇒
///   [`TokenAuth::Valid`] — the registry authenticated the credential and
///   then refused the *endpoint* for policy reasons (cookie-only route,
///   endpoint-scope mismatch), which still proves the token is real
/// * any other 401 / 403 ⇒ [`TokenAuth::Invalid`]
/// * anything else (transport error, 5xx, unexpected status) ⇒
///   [`TokenAuth::Indeterminate`]
///
/// `authorization` is the full `Authorization` header value (callers supply
/// `Bearer <token>` for npm, the raw token for crates.io) so the probe stays
/// agnostic to each registry's auth scheme. `url` is passed in full so a unit
/// test can point the probe at a local responder without a network round-trip.
///
/// `authenticated_denials` exists because some registries authenticate the
/// token BEFORE applying endpoint policy and say so in the error body:
/// crates.io's auth pipeline resolves the token first and only then rejects a
/// cookie-only or out-of-scope route with a distinct message, while an unknown
/// token gets `authentication failed`. Callers with no such registry semantics
/// pass `&[]` and keep the plain 401/403 ⇒ Invalid contract.
#[allow(clippy::too_many_arguments)]
pub(crate) fn probe_token_auth(
    url: &str,
    authorization: &str,
    label: &str,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &anodizer_core::log::StageLogger,
    authenticated_denials: &[&str],
) -> TokenAuth {
    let client = match blocking_client(PROBE_TIMEOUT) {
        Ok(c) => c,
        Err(e) => return TokenAuth::Indeterminate(format!("could not build HTTP client: {e:#}")),
    };
    let auth = authorization.to_string();
    let result = retry_http_blocking_best_effort_deadline(
        RetryLog::new(label, log),
        policy,
        deadline,
        SuccessClass::Strict,
        |_| {
            client
                .get(url)
                .header("Authorization", &auth)
                .header("Accept", "application/json")
                .send()
        },
        |status, body| format!("{status}: {}", redact_bearer_tokens(body)),
    );
    match result {
        Ok(_) => TokenAuth::Valid,
        Err(err) => match http_status(&err) {
            401 | 403 => {
                // Alternate format renders the WHOLE context chain — the
                // "{status}: {body}" message sits below the retry wrapper's
                // outer context, so plain Display would never see the body.
                let body = format!("{err:#}");
                if authenticated_denials.iter().any(|m| body.contains(m)) {
                    TokenAuth::Valid
                } else {
                    TokenAuth::Invalid
                }
            }
            0 => TokenAuth::Indeterminate(format!("network failure: {err:#}")),
            other => TokenAuth::Indeterminate(format!("unexpected HTTP {other}")),
        },
    }
}

/// Whether a registry resource exists (HTTP 200) at `url`.
///
/// Used for the npm duplicate-version warning: an existing `<registry>/<pkg>/
/// <version>` means the publish will be rejected. Any non-2xx (404 = absent,
/// transport error, 5xx) returns `false` — the duplicate warning is
/// best-effort and must never fabricate a false positive from a network blip.
pub(crate) fn probe_version_published(
    url: &str,
    label: &str,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &anodizer_core::log::StageLogger,
) -> bool {
    let client = match blocking_client(PROBE_TIMEOUT) {
        Ok(c) => c,
        Err(_) => return false,
    };
    retry_http_blocking_best_effort_deadline(
        RetryLog::new(label, log),
        policy,
        deadline,
        SuccessClass::Strict,
        |_| client.get(url).send(),
        |status, body| format!("{status}: {}", redact_bearer_tokens(body)),
    )
    .is_ok()
}

/// Like [`probe_version_published`] but preserves the *indeterminate* case:
/// `Ok(true)` = a 200 (visible), `Ok(false)` = a definitive 404 (absent),
/// `Err` = a transport failure or a non-404 status that leaves the answer
/// unknown (the registry could not be consulted).
///
/// Post-publish landing verification needs this three-way split: an npm
/// version is immutable once published, so a transient 5xx or DNS blip must
/// never be reported as "not visible" and fail an already published release — the
/// same fail-closed discipline cargo's [`crate::cargo::published_on_crates_io`]
/// applies. The bare-`bool` [`probe_version_published`] is still correct for
/// the pre-publish duplicate-version *warning*, where an unreachable registry
/// safely folds to "no warning" and the publisher's own conflict handling
/// governs a true duplicate.
pub(crate) fn probe_version_landing(
    url: &str,
    label: &str,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &anodizer_core::log::StageLogger,
) -> anyhow::Result<bool> {
    use anyhow::Context as _;
    let client = blocking_client(PROBE_TIMEOUT).context("build HTTP client for landing probe")?;
    match retry_http_blocking_best_effort_deadline(
        RetryLog::new(label, log),
        policy,
        deadline,
        SuccessClass::Strict,
        |_| client.get(url).send(),
        |status, body| format!("{status}: {}", redact_bearer_tokens(body)),
    ) {
        Ok(_) => Ok(true),
        Err(err) if http_status(&err) == 404 => Ok(false),
        Err(err) => Err(err),
    }
}

/// HTTP verb for a [`classify_http_endpoint`] reachability check. `Get` for a
/// health/whoami/repo GET; `PostJson` for an endpoint (Docker Hub `users/login`)
/// whose credentials travel in a JSON body rather than a header.
pub(crate) enum ProbeMethod {
    Get,
    PostJson(serde_json::Value),
}

/// Credential to attach to a [`classify_http_endpoint`] request. Each publisher
/// supplies the scheme its own publish path uses so the probe authenticates
/// identically to the real upload.
pub(crate) enum ProbeAuth {
    /// No credential — anonymous reachability only (Docker Hub login carries its
    /// credentials in the request body instead).
    None,
    /// `Authorization: Token <token>` (Cloudsmith API scheme).
    Token(String),
    /// `Authorization: Bearer <token>` (Iru API scheme).
    Bearer(String),
    /// HTTP Basic — username + password (generic uploads / Artifactory) or
    /// Gemfury's token-as-username, empty-password scheme.
    Basic { username: String, password: String },
}

/// Severity a *definitive* probe failure maps to. A REQUIRED publisher passes
/// [`FailSeverity::Blocker`] (a proven-unpublishable endpoint must abort before
/// the tag/one-way doors); an OPTIONAL publisher passes
/// [`FailSeverity::Warning`] (report loudly but don't fail the whole release
/// for an optional publisher).
///
/// Only the *definitive* failures (credentials rejected, endpoint unreachable,
/// resource missing) honour this severity; an *indeterminate* result (5xx or an
/// unexpected status — endpoint reachable but not answering cleanly) degrades
/// to [`PreflightCheck::Warning`] regardless, so a transient upstream hiccup
/// never aborts a release whose credentials are actually valid — unless strict
/// preflight is on, which promotes indeterminates to
/// [`PreflightCheck::Blocker`].
#[derive(Clone, Copy)]
pub(crate) enum FailSeverity {
    Blocker,
    Warning,
}

impl FailSeverity {
    /// A REQUIRED publisher's probe failure must abort before the one-way doors
    /// ([`FailSeverity::Blocker`]); an OPTIONAL one's must be reported but not abort
    /// ([`FailSeverity::Warning`]). Derived from the publisher's own
    /// [`required()`](anodizer_core::Publisher::required) so preflight severity
    /// can never be stricter than the publish gate it precedes.
    pub(crate) fn for_required(required: bool) -> Self {
        if required {
            FailSeverity::Blocker
        } else {
            FailSeverity::Warning
        }
    }

    /// Wrap `msg` in the [`PreflightCheck`] severity this maps to. Lets a
    /// publisher with a bespoke probe (chocolatey's `ChocoKeyProbe`) route its
    /// definitive failures through the same required→Blocker / optional→Warning
    /// policy the shared HTTP probes use.
    pub(crate) fn apply(self, msg: String) -> PreflightCheck {
        match self {
            FailSeverity::Blocker => PreflightCheck::Blocker(msg),
            FailSeverity::Warning => PreflightCheck::Warning(msg),
        }
    }
}

/// Build the blocking HTTP client used by the credential-less probes
/// (cloudsmith / gemfury / dockerhub). The mTLS-capable publishers
/// (uploads / artifactory) build their own client via `build_reqwest_client`
/// and pass it to [`probe_http_endpoint`] directly.
pub(crate) fn default_probe_client() -> anyhow::Result<reqwest::blocking::Client> {
    blocking_client(PROBE_TIMEOUT)
}

/// Terminal classification of a single [`classify_http_endpoint`] probe.
pub(crate) enum EndpointStatus {
    /// 2xx / 3xx — host reachable and (if a credential was sent) accepted.
    Reachable,
    /// 401 / 403 — the credential was rejected.
    AuthRejected,
    /// 404 — the probed resource does not exist. For a *resource* probe this is
    /// a failure; for a bare base-URL *reachability* probe it still proves the
    /// host is up (the caller decides — see [`probe_http_endpoint`] vs the
    /// uploads publisher).
    NotFound,
    /// Transport failure (connection refused / DNS / TLS) after the retry policy
    /// is exhausted — the endpoint is unreachable.
    Unreachable(String),
    /// 5xx or an unexpected status — host reachable but not answering cleanly;
    /// verdict indeterminate.
    Indeterminate(String),
}

/// Issue ONE authenticated request against `url` under `policy` and classify the
/// outcome into an [`EndpointStatus`]. `client` is supplied by the caller so an
/// mTLS / custom-CA publisher probes through the same client its publish path
/// uses; `url` is passed in full so a unit test can point at a local responder.
#[allow(clippy::too_many_arguments)]
pub(crate) fn classify_http_endpoint(
    client: &reqwest::blocking::Client,
    method: ProbeMethod,
    url: &str,
    auth: &ProbeAuth,
    label: &str,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &anodizer_core::log::StageLogger,
) -> EndpointStatus {
    let result = retry_http_blocking_best_effort_deadline(
        RetryLog::new(label, log),
        policy,
        deadline,
        // A base-URL HEAD/GET may legitimately 301/302 to a canonical path;
        // a redirect proves reachability, not an auth failure.
        SuccessClass::AllowRedirects,
        |_| {
            let mut req = match &method {
                ProbeMethod::Get => client.get(url),
                ProbeMethod::PostJson(body) => client.post(url).json(body),
            };
            req = req.header("Accept", "application/json");
            req = match auth {
                ProbeAuth::None => req,
                ProbeAuth::Token(t) => req.header("Authorization", format!("Token {t}")),
                ProbeAuth::Bearer(t) => req.bearer_auth(t),
                ProbeAuth::Basic { username, password } => req.basic_auth(username, Some(password)),
            };
            req.send()
        },
        |status, body| format!("{status}: {}", redact_bearer_tokens(body)),
    );
    match result {
        Ok(_) => EndpointStatus::Reachable,
        Err(err) => match http_status(&err) {
            401 | 403 => EndpointStatus::AuthRejected,
            404 => EndpointStatus::NotFound,
            0 => EndpointStatus::Unreachable(format!("{err:#}")),
            other => EndpointStatus::Indeterminate(format!("HTTP {other}")),
        },
    }
}

/// Probe a *resource* endpoint (a health/whoami/repo URL the publish path
/// expects to exist) and map the outcome to a [`PreflightCheck`]:
///
/// * reachable ⇒ [`PreflightCheck::Pass`].
/// * credential rejected (401/403) ⇒ `fail` severity — the publish would fail
///   with the same auth error.
/// * resource missing (404) ⇒ `fail` severity — the target repo/endpoint does
///   not exist.
/// * unreachable (connection refused / DNS / TLS) ⇒ `fail` severity — the exact
///   failure mode a no-op preflight let slip past the one-way doors.
/// * indeterminate (5xx / unexpected) ⇒ [`PreflightCheck::Warning`] — likely
///   transient, must not abort a release whose credentials are actually
///   valid — promoted to [`PreflightCheck::Blocker`] under strict preflight
///   (`strict`, fail-closed).
///
/// A bare base-URL reachability probe (whose root path legitimately 404s on a
/// healthy host) must NOT use this — it should call [`classify_http_endpoint`]
/// directly and treat [`EndpointStatus::NotFound`] as reachable.
#[allow(clippy::too_many_arguments)]
pub(crate) fn probe_http_endpoint(
    client: &reqwest::blocking::Client,
    method: ProbeMethod,
    url: &str,
    auth: &ProbeAuth,
    label: &str,
    fail: FailSeverity,
    strict: bool,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &anodizer_core::log::StageLogger,
) -> PreflightCheck {
    match classify_http_endpoint(client, method, url, auth, label, policy, deadline, log) {
        EndpointStatus::Reachable => PreflightCheck::Pass,
        EndpointStatus::AuthRejected => fail.apply(format!(
            "{label}: endpoint {url} rejected the configured credentials (HTTP 401/403); \
             the publish would fail with the same auth error"
        )),
        EndpointStatus::NotFound => {
            fail.apply(format!("{label}: endpoint {url} not found (HTTP 404)"))
        }
        EndpointStatus::Unreachable(e) => {
            fail.apply(format!("{label}: endpoint {url} unreachable ({e})"))
        }
        EndpointStatus::Indeterminate(e) => anodizer_core::git::indeterminate_check(
            strict,
            format!("{label}: could not verify {url} ({e}); verify the endpoint manually"),
        ),
    }
}

/// Map a *reachability* probe against a bare base URL (or an endpoint that
/// legitimately 404s on a healthy host, e.g. a not-yet-published Gemfury
/// version) to a [`PreflightCheck`]. Only two outcomes are actionable:
///
/// * credential rejected (401/403) ⇒ `fail` severity.
/// * host unreachable (connection refused / DNS / TLS) ⇒ `fail` severity — the
///   failure mode a no-op preflight let slip past the one-way doors.
///
/// A 2xx/3xx and a 404 (host up, resource simply absent) prove the host is
/// reachable, so the probe must not abort on them. A 5xx is indeterminate —
/// degraded to a Warning by default, promoted to a Blocker under strict
/// preflight (`strict`). Use this instead of [`probe_http_endpoint`] whenever a
/// 404 does NOT mean a misconfigured target.
pub(crate) fn reachability_outcome(
    status: EndpointStatus,
    url: &str,
    label: &str,
    fail: FailSeverity,
    strict: bool,
) -> PreflightCheck {
    match status {
        EndpointStatus::Reachable | EndpointStatus::NotFound => PreflightCheck::Pass,
        EndpointStatus::AuthRejected => fail.apply(format!(
            "{label}: endpoint {url} rejected the configured credentials (HTTP 401/403); \
             the publish would fail with the same auth error"
        )),
        EndpointStatus::Unreachable(e) => fail.apply(format!(
            "{label}: endpoint {url} unreachable ({e}); the publish would fail to connect"
        )),
        EndpointStatus::Indeterminate(e) => anodizer_core::git::indeterminate_check(
            strict,
            format!("{label}: could not verify {url} ({e}); verify the endpoint manually"),
        ),
    }
}

/// Where a GitHub-backed publisher's repositories live, which decides the
/// API host its probes read and the repository its pull request goes to.
#[derive(Clone, Copy)]
pub(crate) enum RepoHome<'a> {
    /// The user's own tap, bucket or overlay, on the host `github_urls.api`
    /// names (github.com when unset).
    Configured(Option<&'a anodizer_core::config::GitHubUrlsConfig>),
    /// A fork of a public index on github.com, whose pull request goes to
    /// `upstream` unless `pull_request.base` names another repository.
    PublicIndex {
        upstream: Option<(&'a str, &'a str)>,
    },
}

impl<'a> RepoHome<'a> {
    /// The user's own repository on the run's configured GitHub host.
    pub(crate) fn configured(ctx: &'a Context) -> Self {
        Self::Configured(ctx.config.github_urls.as_ref())
    }

    /// The API base this home's repositories are read from, through the same
    /// resolvers the publish path's PR and branch lookups use.
    fn api_base<E: anodizer_core::EnvSource + ?Sized>(self, env: &E) -> String {
        match self {
            Self::Configured(urls) => anodizer_core::github_host::api_base(urls, env),
            Self::PublicIndex { .. } => anodizer_core::github_host::public_index_api_base(env),
        }
    }

    fn default_pr_upstream(self) -> Option<(&'a str, &'a str)> {
        match self {
            Self::Configured(_) => None,
            Self::PublicIndex { upstream } => upstream,
        }
    }
}

/// Probe `GET {api_base}/repos/{owner}/{repo}` to prove the target
/// index/fork repo exists and `token` can push to it, the base read from
/// `home` (see [`RepoHome`]). See [`github_repo_check_at`] for the outcome
/// mapping.
pub(crate) fn github_repo_check<E: anodizer_core::EnvSource + ?Sized>(
    probe: &GithubRepoProbe<'_>,
    home: RepoHome<'_>,
    env: &E,
    log: &anodizer_core::log::StageLogger,
) -> PreflightCheck {
    let base = home.api_base(env);
    let url = format!("{base}/repos/{}/{}", probe.owner, probe.repo);
    github_repo_check_at(&url, probe, log)
}

/// `url`-taking core of [`github_repo_check`] so a unit test can drive the
/// status/permission mapping against a local responder.
///
/// * 404 ⇒ [`PreflightCheck::Blocker`] (repo missing under a good token)
/// * 401 / 403 without a rate-limit signal ⇒ [`PreflightCheck::Blocker`]
///   (the token cannot read the repo)
/// * 429, or 401 / 403 carrying a `Retry-After` / `X-RateLimit-Remaining: 0`
///   header ⇒ [`PreflightCheck::Warning`] (a transient GitHub rate limit must
///   not abort a release that would otherwise succeed)
/// * 200 with `permissions.push == false` ⇒ [`PreflightCheck::Warning`]
/// * 200 with `permissions` absent (unauthenticated read) ⇒
///   [`PreflightCheck::Warning`] (push scope undeterminable)
/// * 200 with `permissions.push == true` ⇒ [`PreflightCheck::Pass`]
/// * transport failure / other status ⇒ [`PreflightCheck::Warning`]
///
/// Every `Warning` above is an *indeterminate* outcome; under strict
/// preflight (`strict`) the shared mapper promotes them to
/// [`PreflightCheck::Blocker`]. `push_denied` stays a Warning either way —
/// it is this caller's definitive optional-publisher severity.
pub(crate) fn github_repo_check_at(
    url: &str,
    probe: &GithubRepoProbe<'_>,
    log: &anodizer_core::log::StageLogger,
) -> PreflightCheck {
    let (owner, repo) = (probe.owner, probe.repo);
    anodizer_core::git::github_repo_push_check(
        url,
        probe,
        anodizer_core::git::RepoAccessOutcomes {
            // A tap/index the token cannot push to only degrades this one
            // publisher, so warn rather than block the whole release.
            push_denied: PreflightCheck::Warning(format!(
                "token cannot push to {owner}/{repo}; the publish PR/commit will fail"
            )),
            missing_or_denied: PreflightCheck::Blocker(format!(
                "index/fork repo {owner}/{repo} not found or token lacks read access"
            )),
        },
        log,
    )
}

/// Resolve a publisher's repository config to owner/name + token and run
/// [`github_repo_check`].
///
/// Returns [`PreflightCheck::Pass`] (silent) when the repo's owner/name are not
/// both set: an absent target is config-validation territory, and the run path
/// already fails loud on it — the preflight must not manufacture a duplicate
/// blocker for a config error caught elsewhere. owner/name are rendered through
/// the same template engine the publish path uses so `{{ .Env.X }}`-templated
/// coordinates probe their resolved value.
pub(crate) fn github_repo_config_check(
    ctx: &Context,
    repo: Option<&anodizer_core::config::RepositoryConfig>,
    home: RepoHome<'_>,
    preferred_env: &str,
    policy: &RetryPolicy,
) -> PreflightCheck {
    // A `git.url` override routes the push over SSH / to a self-hosted GHE
    // host, not api.github.com. Probing github.com for those coordinates would
    // false-404 a repo that lives elsewhere, and an SSH-key push is not what a
    // REST-token read probe measures. Defer to the publish path's own checks.
    if repo
        .and_then(|r| r.git.as_ref())
        .and_then(|g| g.url.as_deref())
        .is_some_and(|u| !u.trim().is_empty())
    {
        return PreflightCheck::Pass;
    }
    let Some((owner_raw, name_raw)) = crate::util::resolve_repo_owner_name(repo) else {
        return PreflightCheck::Pass;
    };
    let owner = ctx.render_template(&owner_raw).unwrap_or(owner_raw);
    let name = ctx.render_template(&name_raw).unwrap_or(name_raw);
    if owner.trim().is_empty() || name.trim().is_empty() {
        return PreflightCheck::Pass;
    }
    let token = match crate::util::resolve_repo_token(ctx, repo, Some(preferred_env)) {
        Ok(token) => token,
        Err(e) => return PreflightCheck::Blocker(format!("{owner}/{name}: {e:#}")),
    };
    let push = github_repo_check(
        &GithubRepoProbe {
            owner: &owner,
            repo: &name,
            token: token.as_deref(),
            policy,
            deadline: ctx.retry_deadline(),
            strict: ctx.preflight_is_strict(),
        },
        home,
        ctx.env_source(),
        &ctx.logger("preflight"),
    );
    push.merge(pull_request_token_check(
        ctx,
        repo,
        home,
        (&owner, &name),
        preferred_env,
        policy,
    ))
}

/// Probe the repository a publisher opens its pull request against, with the
/// token the pull request is opened with ([`crate::util::resolve_pr_token`]).
///
/// The pull request opens when `pull_request.enabled` is true, against
/// `pull_request.base` (else the fork), or always, against `pull_request.base`
/// else the upstream of a [`RepoHome::PublicIndex`] (krew, winget). The probe
/// runs even when the push probe read the same repository with the same
/// token: a token that may push need not be one that may open a pull request
/// (a fine-grained token with contents but not pull-request write). Nothing
/// is probed when no token resolves, since `gh` then opens the pull request
/// with its own login.
fn pull_request_token_check(
    ctx: &Context,
    repo: Option<&anodizer_core::config::RepositoryConfig>,
    home: RepoHome<'_>,
    (fork_owner, fork_name): (&str, &str),
    preferred_env: &str,
    policy: &RetryPolicy,
) -> PreflightCheck {
    let pr_enabled = repo
        .and_then(|r| r.pull_request.as_ref())
        .is_some_and(|pr| pr.enabled == Some(true));
    let (fallback_owner, fallback_name) = match (pr_enabled, home.default_pr_upstream()) {
        (true, _) => (fork_owner, fork_name),
        (false, Some(upstream)) => upstream,
        (false, None) => return PreflightCheck::Pass,
    };
    let pr_token = match crate::util::resolve_pr_token(ctx, repo, Some(preferred_env)) {
        Ok(Some(token)) => token,
        Ok(None) => return PreflightCheck::Pass,
        Err(e) => return PreflightCheck::Blocker(format!("{fork_owner}/{fork_name}: {e:#}")),
    };
    let (owner, name) =
        crate::util::resolve_upstream_coords(repo, fallback_owner, fallback_name, &|s| {
            ctx.render_template(s).unwrap_or_else(|_| s.to_string())
        });
    let probe = GithubRepoProbe {
        owner: &owner,
        repo: &name,
        token: Some(&pr_token),
        policy,
        deadline: ctx.retry_deadline(),
        strict: ctx.preflight_is_strict(),
    };
    let base = home.api_base(ctx.env_source());
    github_pull_request_repo_check_at(
        &format!("{base}/repos/{owner}/{name}"),
        &probe,
        &ctx.logger("preflight"),
    )
}

/// Ask whether `probe.token` may open a pull request on the repository at
/// `repo_url` (`{api_base}/repos/{owner}/{repo}`), without opening one.
///
/// Sends `POST {repo_url}/pulls` with an empty JSON object. GitHub checks the
/// token's right to the endpoint before it validates the body, so:
///
/// * 422 (`"base", "head" weren't supplied`) ⇒ `Pass`: the token may open it
/// * 401 / 403 without a rate-limit signal ⇒ `Blocker` naming
///   `repository.pull_request.token` ([`crate::util::PR_TOKEN_REMEDY`]): a
///   fine-grained token cannot open a pull request on a public repository
///   its owner is not a member of, and reading that repository (which any
///   token can) proves nothing
/// * 404 ⇒ `Blocker`: the repository is missing or the token cannot read it
/// * rate limit, 5xx, transport failure, any other status ⇒ indeterminate
///   (`Warning`, `Blocker` under strict preflight)
///
/// The body names neither `head` nor `base`, so no pull request can result.
pub(crate) fn github_pull_request_repo_check_at(
    repo_url: &str,
    probe: &GithubRepoProbe<'_>,
    log: &anodizer_core::log::StageLogger,
) -> PreflightCheck {
    use anodizer_core::git::{RepoProbe, indeterminate_check};
    let (owner, repo) = (probe.owner, probe.repo);
    let client = match anodizer_core::http::blocking_client(anodizer_core::git::REPO_PROBE_TIMEOUT)
    {
        Ok(c) => c,
        Err(e) => {
            return indeterminate_check(
                probe.strict,
                format!(
                    "could not check that the pull request token may open a pull request on \
                     {owner}/{repo} ({e:#}); verify the token manually"
                ),
            );
        }
    };
    let url = format!("{repo_url}/pulls");
    let token = probe.token.filter(|t| !t.is_empty());
    let outcome = anodizer_core::git::repo_probe(
        "github pull request probe",
        || {
            let b = client
                .post(&url)
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28")
                .header("Content-Type", "application/json")
                .body("{}");
            match token {
                Some(tok) => b.header("Authorization", format!("Bearer {tok}")),
                None => b,
            }
        },
        anodizer_core::git::response_is_rate_limited,
        probe.policy,
        probe.deadline,
        log,
    );
    match outcome {
        RepoProbe::ValidationFailed => PreflightCheck::Pass,
        RepoProbe::AuthDenied => PreflightCheck::Blocker(format!(
            "the pull request token may not open a pull request on {owner}/{repo} (HTTP \
             401/403), so the branch would be pushed and the pull request would fail. {}",
            crate::util::PR_TOKEN_REMEDY
        )),
        RepoProbe::Missing => PreflightCheck::Blocker(format!(
            "pull request repo {owner}/{repo} not found or the pull request token lacks read \
             access; the pull request would fail"
        )),
        RepoProbe::Body(_) | RepoProbe::RateLimited | RepoProbe::Inconclusive(_) => {
            let reason = match outcome {
                RepoProbe::Body(_) => "unexpected HTTP 2xx".to_string(),
                other => other.to_string(),
            };
            indeterminate_check(
                probe.strict,
                format!(
                    "could not check that the pull request token may open a pull request on \
                     {owner}/{repo} ({reason}); verify the token manually"
                ),
            )
        }
    }
}

/// Run [`github_repo_config_check`] over every active entry of a
/// GitHub-repo-backed publisher and merge the per-entry outcomes into a
/// single [`PreflightCheck`] (worst severity wins).
///
/// `entries` is the publisher's pre-selected entry stream (each publisher
/// supplies its own crate-universe / flat-list projection so the iterated
/// universe — crate-keyed configs vs. top-level casks — stays at the call
/// site). `is_active` is the per-entry gate; it is caller-supplied because
/// the publisher schemas disagree on whether a `skip` field exists, so no
/// single predicate fits every caller. `repo` extracts the entry's
/// repository coordinates. Inactive entries are skipped without probing.
pub(crate) fn for_each_active_github_repo<'e, E, G, R>(
    ctx: &Context,
    home: RepoHome<'_>,
    policy: &RetryPolicy,
    token_env: &str,
    entries: impl Iterator<Item = E>,
    is_active: G,
    repo: R,
) -> PreflightCheck
where
    E: Copy,
    G: Fn(E) -> bool,
    R: Fn(E) -> Option<&'e anodizer_core::config::RepositoryConfig>,
{
    fold_active_checks(entries, is_active, |entry| {
        github_repo_config_check(ctx, repo(entry), home, token_env, policy)
    })
}

/// Iterate `entries`, run `check` on each active entry, and merge the
/// outcomes (worst severity wins). The IO-bound check is injected so the
/// gate/merge orchestration can be unit-tested without a live probe.
fn fold_active_checks<E, G, C>(
    entries: impl Iterator<Item = E>,
    is_active: G,
    check: C,
) -> PreflightCheck
where
    E: Copy,
    G: Fn(E) -> bool,
    C: Fn(E) -> PreflightCheck,
{
    let mut acc = PreflightCheck::Pass;
    for entry in entries {
        if is_active(entry) {
            acc = acc.merge(check(entry));
        }
    }
    acc
}

#[cfg(test)]
mod tests {
    use super::*;
    use anodizer_core::test_helpers::responder::spawn_oneshot_http_responder;

    fn fast_retry() -> RetryPolicy {
        RetryPolicy {
            max_attempts: 1,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(1),
        }
    }

    fn http(status_line: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    #[test]
    fn fold_active_checks_merges_active_entries_to_worst_severity() {
        // Two active entries; the second's check fails (Blocker). The merge
        // must report the worst severity across the active universe.
        let entries = [
            (true, PreflightCheck::Warning("w".into())),
            (true, PreflightCheck::Blocker("missing repo".into())),
        ];
        let out = fold_active_checks(
            entries.iter(),
            |e: &(bool, PreflightCheck)| e.0,
            |e: &(bool, PreflightCheck)| e.1.clone(),
        );
        assert!(matches!(out, PreflightCheck::Blocker(_)));
    }

    #[test]
    fn fold_active_checks_skips_inactive_entries() {
        // The only Blocker lives on an inactive entry; the gate must skip it so
        // it never reaches the merge — result stays Pass.
        let entries = [
            (true, PreflightCheck::Pass),
            (false, PreflightCheck::Blocker("must-not-count".into())),
        ];
        let out = fold_active_checks(
            entries.iter(),
            |e: &(bool, PreflightCheck)| e.0,
            |e: &(bool, PreflightCheck)| e.1.clone(),
        );
        assert!(matches!(out, PreflightCheck::Pass));
    }

    #[test]
    fn merge_keeps_most_severe() {
        let b = PreflightCheck::Blocker("b".into());
        let w = PreflightCheck::Warning("w".into());
        assert!(matches!(
            merge(PreflightCheck::Pass, w.clone()),
            PreflightCheck::Warning(_)
        ));
        assert!(matches!(
            merge(w.clone(), b.clone()),
            PreflightCheck::Blocker(_)
        ));
        assert!(matches!(merge(b, w), PreflightCheck::Blocker(_)));
        assert!(matches!(
            merge(PreflightCheck::Pass, PreflightCheck::Pass),
            PreflightCheck::Pass
        ));
    }

    #[test]
    fn token_auth_valid_on_200() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, _c) = spawn_oneshot_http_responder(vec![Box::leak(
            http("200 OK", r#"{"username":"me"}"#).into_boxed_str(),
        )]);
        let url = format!("http://{addr}/-/whoami");
        assert!(matches!(
            probe_token_auth(
                &url,
                "Bearer t",
                "test",
                &fast_retry(),
                None,
                anodizer_core::test_helpers::test_logger(),
                &[],
            ),
            TokenAuth::Valid
        ));
    }

    #[test]
    fn token_auth_invalid_on_401() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, _c) = spawn_oneshot_http_responder(vec![Box::leak(
            http("401 Unauthorized", "").into_boxed_str(),
        )]);
        let url = format!("http://{addr}/-/whoami");
        assert!(matches!(
            probe_token_auth(
                &url,
                "Bearer bad",
                "test",
                &fast_retry(),
                None,
                anodizer_core::test_helpers::test_logger(),
                &[],
            ),
            TokenAuth::Invalid
        ));
    }

    #[test]
    fn token_auth_invalid_on_403() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, _c) = spawn_oneshot_http_responder(vec![Box::leak(
            http("403 Forbidden", "").into_boxed_str(),
        )]);
        let url = format!("http://{addr}/me");
        assert!(matches!(
            probe_token_auth(
                &url,
                "raw-token",
                "test",
                &fast_retry(),
                None,
                anodizer_core::test_helpers::test_logger(),
                &[],
            ),
            TokenAuth::Invalid
        ));
    }

    #[test]
    fn token_auth_valid_on_403_matching_authenticated_denial() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, _c) = spawn_oneshot_http_responder(vec![Box::leak(
            http(
                "403 Forbidden",
                r#"{"errors":[{"detail":"this action can only be performed on the crates.io website"}]}"#,
            )
            .into_boxed_str(),
        )]);
        let url = format!("http://{addr}/me");
        assert!(matches!(
            probe_token_auth(
                &url,
                "raw-token",
                "test",
                &fast_retry(),
                None,
                anodizer_core::test_helpers::test_logger(),
                &["this action can only be performed on the crates.io website"],
            ),
            TokenAuth::Valid
        ));
    }

    #[test]
    fn token_auth_invalid_on_403_when_body_matches_no_denial_marker() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, _c) = spawn_oneshot_http_responder(vec![Box::leak(
            http(
                "403 Forbidden",
                r#"{"errors":[{"detail":"authentication failed"}]}"#,
            )
            .into_boxed_str(),
        )]);
        let url = format!("http://{addr}/me");
        assert!(matches!(
            probe_token_auth(
                &url,
                "raw-token",
                "test",
                &fast_retry(),
                None,
                anodizer_core::test_helpers::test_logger(),
                &["this action can only be performed on the crates.io website"],
            ),
            TokenAuth::Invalid
        ));
    }

    #[test]
    fn token_auth_indeterminate_on_network_error() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let addr = anodizer_core::test_helpers::refusing_addr::refusing_addr();
        let url = format!("http://{addr}/-/whoami");
        assert!(matches!(
            probe_token_auth(
                &url,
                "Bearer t",
                "test",
                &fast_retry(),
                None,
                anodizer_core::test_helpers::test_logger(),
                &[],
            ),
            TokenAuth::Indeterminate(_)
        ));
    }

    #[test]
    fn version_published_true_on_200() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, _c) = spawn_oneshot_http_responder(vec![Box::leak(
            http("200 OK", r#"{"version":"1.0.0"}"#).into_boxed_str(),
        )]);
        let url = format!("http://{addr}/pkg/1.0.0");
        assert!(probe_version_published(
            &url,
            "test",
            &fast_retry(),
            None,
            anodizer_core::test_helpers::test_logger()
        ));
    }

    #[test]
    fn version_published_false_on_404() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, _c) = spawn_oneshot_http_responder(vec![Box::leak(
            http("404 Not Found", "").into_boxed_str(),
        )]);
        let url = format!("http://{addr}/pkg/9.9.9");
        assert!(!probe_version_published(
            &url,
            "test",
            &fast_retry(),
            None,
            anodizer_core::test_helpers::test_logger()
        ));
    }

    #[test]
    fn github_repo_pass_when_push_true() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, _c) = spawn_oneshot_http_responder(vec![Box::leak(
            http("200 OK", r#"{"permissions":{"push":true}}"#).into_boxed_str(),
        )]);
        let url = format!("http://{addr}/repos/o/r");
        assert!(matches!(
            github_repo_check_at(
                &url,
                &GithubRepoProbe {
                    owner: "o",
                    repo: "r",
                    token: Some("tok"),
                    policy: &fast_retry(),
                    deadline: None,
                    strict: false,
                },
                anodizer_core::test_helpers::test_logger(),
            ),
            PreflightCheck::Pass
        ));
    }

    #[test]
    fn github_repo_check_resolves_base_from_env_override() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        // The probe must route through the shared github_host::api_base resolver:
        // the env override redirects it to the local responder instead of
        // the hardcoded public host.
        let (addr, calls) = spawn_oneshot_http_responder(vec![Box::leak(
            http("200 OK", r#"{"permissions":{"push":true}}"#).into_boxed_str(),
        )]);
        let env = anodizer_core::MapEnvSource::new()
            .with("ANODIZER_GITHUB_API_BASE", format!("http://{addr}"));
        assert!(matches!(
            github_repo_check(
                &GithubRepoProbe {
                    owner: "o",
                    repo: "r",
                    token: Some("tok"),
                    policy: &fast_retry(),
                    deadline: None,
                    strict: false,
                },
                RepoHome::Configured(None),
                &env,
                anodizer_core::test_helpers::test_logger(),
            ),
            PreflightCheck::Pass
        ));
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "probe must hit the env-resolved base"
        );
    }

    #[test]
    fn github_repo_warns_when_push_false() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, _c) = spawn_oneshot_http_responder(vec![Box::leak(
            http("200 OK", r#"{"permissions":{"push":false}}"#).into_boxed_str(),
        )]);
        let url = format!("http://{addr}/repos/o/r");
        match github_repo_check_at(
            &url,
            &GithubRepoProbe {
                owner: "o",
                repo: "r",
                token: Some("tok"),
                policy: &fast_retry(),
                deadline: None,
                strict: false,
            },
            anodizer_core::test_helpers::test_logger(),
        ) {
            PreflightCheck::Warning(m) => assert!(m.contains("cannot push"), "{m}"),
            other => panic!("expected Warning, got {other:?}"),
        }
    }

    #[test]
    fn github_repo_warns_when_permissions_absent() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, _c) = spawn_oneshot_http_responder(vec![Box::leak(
            http("200 OK", r#"{"full_name":"o/r"}"#).into_boxed_str(),
        )]);
        let url = format!("http://{addr}/repos/o/r");
        assert!(matches!(
            github_repo_check_at(
                &url,
                &GithubRepoProbe {
                    owner: "o",
                    repo: "r",
                    token: None,
                    policy: &fast_retry(),
                    deadline: None,
                    strict: false,
                },
                anodizer_core::test_helpers::test_logger(),
            ),
            PreflightCheck::Warning(_)
        ));
    }

    #[test]
    fn github_repo_blocks_on_404() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, _c) = spawn_oneshot_http_responder(vec![Box::leak(
            http("404 Not Found", "").into_boxed_str(),
        )]);
        let url = format!("http://{addr}/repos/o/missing");
        match github_repo_check_at(
            &url,
            &GithubRepoProbe {
                owner: "o",
                repo: "missing",
                token: Some("tok"),
                policy: &fast_retry(),
                deadline: None,
                strict: false,
            },
            anodizer_core::test_helpers::test_logger(),
        ) {
            PreflightCheck::Blocker(m) => assert!(m.contains("not found"), "{m}"),
            other => panic!("expected Blocker, got {other:?}"),
        }
    }

    #[test]
    fn github_repo_blocks_on_403() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, _c) = spawn_oneshot_http_responder(vec![Box::leak(
            http("403 Forbidden", "").into_boxed_str(),
        )]);
        let url = format!("http://{addr}/repos/o/r");
        assert!(matches!(
            github_repo_check_at(
                &url,
                &GithubRepoProbe {
                    owner: "o",
                    repo: "r",
                    token: Some("tok"),
                    policy: &fast_retry(),
                    deadline: None,
                    strict: false,
                },
                anodizer_core::test_helpers::test_logger(),
            ),
            PreflightCheck::Blocker(_)
        ));
    }

    /// A raw HTTP response with one extra header line beyond `Content-Length`,
    /// for exercising the rate-limit header inspection.
    fn http_with_header(status_line: &str, header: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status_line}\r\n{header}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    #[test]
    fn github_repo_warns_on_rate_limited_403() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        // A secondary-rate-limit 403 carries `X-RateLimit-Remaining: 0`; it is
        // transient and must NOT block a release whose token is actually valid.
        let (addr, _c) = spawn_oneshot_http_responder(vec![Box::leak(
            http_with_header("403 Forbidden", "X-RateLimit-Remaining: 0", "").into_boxed_str(),
        )]);
        let url = format!("http://{addr}/repos/o/r");
        assert!(
            matches!(
                github_repo_check_at(
                    &url,
                    &GithubRepoProbe {
                        owner: "o",
                        repo: "r",
                        token: Some("tok"),
                        policy: &fast_retry(),
                        deadline: None,
                        strict: false,
                    },
                    anodizer_core::test_helpers::test_logger(),
                ),
                PreflightCheck::Warning(_)
            ),
            "rate-limited 403 must degrade to Warning, not Blocker"
        );
    }

    #[test]
    fn github_repo_warns_on_retry_after_403() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, _c) = spawn_oneshot_http_responder(vec![Box::leak(
            http_with_header("403 Forbidden", "Retry-After: 60", "").into_boxed_str(),
        )]);
        let url = format!("http://{addr}/repos/o/r");
        assert!(matches!(
            github_repo_check_at(
                &url,
                &GithubRepoProbe {
                    owner: "o",
                    repo: "r",
                    token: Some("tok"),
                    policy: &fast_retry(),
                    deadline: None,
                    strict: false,
                },
                anodizer_core::test_helpers::test_logger(),
            ),
            PreflightCheck::Warning(_)
        ));
    }

    #[test]
    fn github_repo_warns_on_429() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, _c) = spawn_oneshot_http_responder(vec![Box::leak(
            http("429 Too Many Requests", "").into_boxed_str(),
        )]);
        let url = format!("http://{addr}/repos/o/r");
        assert!(matches!(
            github_repo_check_at(
                &url,
                &GithubRepoProbe {
                    owner: "o",
                    repo: "r",
                    token: Some("tok"),
                    policy: &fast_retry(),
                    deadline: None,
                    strict: false,
                },
                anodizer_core::test_helpers::test_logger(),
            ),
            PreflightCheck::Warning(_)
        ));
    }

    #[test]
    fn github_repo_config_check_skips_probe_for_ssh_git_url() {
        // A `git.url` SSH/GHE override pushes elsewhere than api.github.com;
        // the probe must short-circuit to Pass WITHOUT a network round-trip
        // (a bound-then-dropped port would show up as a Warning, not Pass, if
        // the probe ran).
        use anodizer_core::config::{GitRepoConfig, RepositoryConfig};
        let repo = RepositoryConfig {
            owner: Some("o".into()),
            name: Some("r".into()),
            git: Some(GitRepoConfig {
                url: Some("ssh://git@ghe.corp.example/o/r.git".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let ctx = anodizer_core::context::Context::test_fixture();
        assert!(matches!(
            github_repo_config_check(
                &ctx,
                Some(&repo),
                RepoHome::Configured(None),
                "GITHUB_TOKEN",
                &fast_retry(),
            ),
            PreflightCheck::Pass
        ));
    }

    #[test]
    fn github_repo_warns_on_network_error() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let addr = anodizer_core::test_helpers::refusing_addr::refusing_addr();
        let url = format!("http://{addr}/repos/o/r");
        assert!(matches!(
            github_repo_check_at(
                &url,
                &GithubRepoProbe {
                    owner: "o",
                    repo: "r",
                    token: Some("tok"),
                    policy: &fast_retry(),
                    deadline: None,
                    strict: false,
                },
                anodizer_core::test_helpers::test_logger(),
            ),
            PreflightCheck::Warning(_)
        ));
    }

    #[test]
    fn classify_reachable_on_200() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, _c) =
            spawn_oneshot_http_responder(vec![Box::leak(http("200 OK", "ok").into_boxed_str())]);
        let client = default_probe_client().expect("client");
        let url = format!("http://{addr}/health");
        assert!(matches!(
            classify_http_endpoint(
                &client,
                ProbeMethod::Get,
                &url,
                &ProbeAuth::Token("t".into()),
                "test",
                &fast_retry(),
                None,
                anodizer_core::test_helpers::test_logger(),
            ),
            EndpointStatus::Reachable
        ));
    }

    #[test]
    fn classify_auth_rejected_on_401() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, _c) = spawn_oneshot_http_responder(vec![Box::leak(
            http("401 Unauthorized", "").into_boxed_str(),
        )]);
        let client = default_probe_client().expect("client");
        let url = format!("http://{addr}/health");
        assert!(matches!(
            classify_http_endpoint(
                &client,
                ProbeMethod::Get,
                &url,
                &ProbeAuth::Basic {
                    username: "bad".into(),
                    password: String::new()
                },
                "test",
                &fast_retry(),
                None,
                anodizer_core::test_helpers::test_logger(),
            ),
            EndpointStatus::AuthRejected
        ));
    }

    #[test]
    fn classify_not_found_on_404() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, _c) = spawn_oneshot_http_responder(vec![Box::leak(
            http("404 Not Found", "").into_boxed_str(),
        )]);
        let client = default_probe_client().expect("client");
        let url = format!("http://{addr}/missing");
        assert!(matches!(
            classify_http_endpoint(
                &client,
                ProbeMethod::Get,
                &url,
                &ProbeAuth::None,
                "test",
                &fast_retry(),
                None,
                anodizer_core::test_helpers::test_logger(),
            ),
            EndpointStatus::NotFound
        ));
    }

    #[test]
    fn classify_unreachable_on_closed_port() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let addr = anodizer_core::test_helpers::refusing_addr::refusing_addr();
        let client = default_probe_client().expect("client");
        let url = format!("http://{addr}/health");
        assert!(matches!(
            classify_http_endpoint(
                &client,
                ProbeMethod::Get,
                &url,
                &ProbeAuth::None,
                "test",
                &fast_retry(),
                None,
                anodizer_core::test_helpers::test_logger(),
            ),
            EndpointStatus::Unreachable(_)
        ));
    }

    #[test]
    fn probe_http_endpoint_blocks_on_404_when_required() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, _c) = spawn_oneshot_http_responder(vec![Box::leak(
            http("404 Not Found", "").into_boxed_str(),
        )]);
        let client = default_probe_client().expect("client");
        let url = format!("http://{addr}/repo");
        match probe_http_endpoint(
            &client,
            ProbeMethod::Get,
            &url,
            &ProbeAuth::Token("t".into()),
            "test",
            FailSeverity::Blocker,
            false,
            &fast_retry(),
            None,
            anodizer_core::test_helpers::test_logger(),
        ) {
            PreflightCheck::Blocker(m) => assert!(m.contains("not found"), "{m}"),
            other => panic!("expected Blocker, got {other:?}"),
        }
    }

    #[test]
    fn probe_http_endpoint_warns_on_404_when_optional() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, _c) = spawn_oneshot_http_responder(vec![Box::leak(
            http("404 Not Found", "").into_boxed_str(),
        )]);
        let client = default_probe_client().expect("client");
        let url = format!("http://{addr}/repo");
        assert!(matches!(
            probe_http_endpoint(
                &client,
                ProbeMethod::Get,
                &url,
                &ProbeAuth::Token("t".into()),
                "test",
                FailSeverity::Warning,
                false,
                &fast_retry(),
                None,
                anodizer_core::test_helpers::test_logger(),
            ),
            PreflightCheck::Warning(_)
        ));
    }

    #[test]
    fn reachability_outcome_passes_on_not_found() {
        // A bare base-URL / not-yet-published-version 404 still proves the host
        // is reachable — never a failure for a reachability probe.
        assert!(matches!(
            reachability_outcome(
                EndpointStatus::NotFound,
                "http://x/y",
                "test",
                FailSeverity::Blocker,
                false
            ),
            PreflightCheck::Pass
        ));
    }

    #[test]
    fn reachability_outcome_blocks_on_auth_when_required() {
        match reachability_outcome(
            EndpointStatus::AuthRejected,
            "http://x/y",
            "test",
            FailSeverity::Blocker,
            false,
        ) {
            PreflightCheck::Blocker(m) => assert!(m.contains("rejected"), "{m}"),
            other => panic!("expected Blocker, got {other:?}"),
        }
    }

    #[test]
    fn reachability_outcome_indeterminate_warns_lenient_blocks_strict() {
        match reachability_outcome(
            EndpointStatus::Indeterminate("HTTP 503".into()),
            "http://x/y",
            "test",
            FailSeverity::Blocker,
            false,
        ) {
            PreflightCheck::Warning(m) => assert!(m.contains("could not verify"), "{m}"),
            other => panic!("expected Warning, got {other:?}"),
        }
        match reachability_outcome(
            EndpointStatus::Indeterminate("HTTP 503".into()),
            "http://x/y",
            "test",
            FailSeverity::Blocker,
            true,
        ) {
            PreflightCheck::Blocker(m) => assert!(m.contains("could not verify"), "{m}"),
            other => panic!("strict must promote indeterminate to Blocker, got {other:?}"),
        }
    }

    #[test]
    fn probe_http_endpoint_indeterminate_warns_lenient_blocks_strict() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        // 500 twice: one response per probe run (the responder is one-shot per
        // scripted line).
        for (strict, want_blocker) in [(false, false), (true, true)] {
            let (addr, _c) = spawn_oneshot_http_responder(vec![Box::leak(
                http("500 Internal Server Error", "").into_boxed_str(),
            )]);
            let client = default_probe_client().expect("client");
            let url = format!("http://{addr}/health");
            let out = probe_http_endpoint(
                &client,
                ProbeMethod::Get,
                &url,
                &ProbeAuth::None,
                "test",
                FailSeverity::Warning,
                strict,
                &fast_retry(),
                None,
                anodizer_core::test_helpers::test_logger(),
            );
            match (want_blocker, out) {
                (false, PreflightCheck::Warning(_)) => {}
                (true, PreflightCheck::Blocker(_)) => {}
                (_, other) => panic!("strict={strict}: unexpected outcome {other:?}"),
            }
        }
    }

    #[test]
    fn probe_http_endpoint_strict_keeps_definitive_severity() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        // A definitive 404 under strict keeps the caller's fail severity —
        // strict only touches indeterminate outcomes.
        let (addr, _c) = spawn_oneshot_http_responder(vec![Box::leak(
            http("404 Not Found", "").into_boxed_str(),
        )]);
        let client = default_probe_client().expect("client");
        let url = format!("http://{addr}/repo");
        assert!(matches!(
            probe_http_endpoint(
                &client,
                ProbeMethod::Get,
                &url,
                &ProbeAuth::None,
                "test",
                FailSeverity::Warning,
                true,
                &fast_retry(),
                None,
                anodizer_core::test_helpers::test_logger(),
            ),
            PreflightCheck::Warning(_)
        ));
    }

    #[test]
    fn probe_post_json_reaches_login_endpoint() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let (addr, calls) = spawn_oneshot_http_responder(vec![Box::leak(
            http("200 OK", r#"{"token":"jwt"}"#).into_boxed_str(),
        )]);
        let client = default_probe_client().expect("client");
        let url = format!("http://{addr}/v2/users/login/");
        let body = serde_json::json!({ "username": "u", "password": "p" });
        assert!(matches!(
            probe_http_endpoint(
                &client,
                ProbeMethod::PostJson(body),
                &url,
                &ProbeAuth::None,
                "test",
                FailSeverity::Warning,
                false,
                &fast_retry(),
                None,
                anodizer_core::test_helpers::test_logger(),
            ),
            PreflightCheck::Pass
        ));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    fn leak(status_line: &str, header: &str, body: &str) -> &'static str {
        Box::leak(
            format!(
                "HTTP/1.1 {status_line}\r\n{header}Content-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_boxed_str(),
        )
    }

    const DENIED_BODY: &str =
        r#"{"message":"Resource not accessible by personal access token","status":"403"}"#;
    const UNPROCESSABLE_BODY: &str =
        r#"{"message":"Invalid request.\n\n\"base\", \"head\" weren't supplied.","status":"422"}"#;

    /// The pull-request probe asks GitHub to open a pull request with an
    /// empty body, which can open none: a 422 means the token may open one,
    /// a 401 / 403 that it may not (the cfgd v0.12.1 failure, a token that
    /// reads the public upstream but cannot open a pull request there), a 404
    /// that the repository is out of its reach, and a rate limit or 5xx is
    /// indeterminate.
    #[test]
    fn the_pull_request_probe_asks_to_open_a_pull_request_it_cannot_open() {
        use anodizer_core::test_helpers::scripted_responder::{
            ScriptedRoute, spawn_scripted_responder,
        };
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        enum Want {
            Pass,
            Blocker(&'static [&'static str]),
            Indeterminate,
        }
        let cases: [(&str, &'static str, Want); 6] = [
            (
                "422",
                leak("422 Unprocessable Entity", "", UNPROCESSABLE_BODY),
                Want::Pass,
            ),
            (
                "403",
                leak("403 Forbidden", "", DENIED_BODY),
                Want::Blocker(&[
                    "may not open a pull request on o/r",
                    "repository.pull_request.token",
                    "public_repo",
                ]),
            ),
            (
                "401",
                leak("401 Unauthorized", "", "{}"),
                Want::Blocker(&["repository.pull_request.token"]),
            ),
            (
                "404",
                leak("404 Not Found", "", "{}"),
                Want::Blocker(&["o/r not found"]),
            ),
            (
                "rate-limited 403",
                leak("403 Forbidden", "X-RateLimit-Remaining: 0\r\n", "{}"),
                Want::Indeterminate,
            ),
            (
                "500",
                leak("500 Internal Server Error", "", "{}"),
                Want::Indeterminate,
            ),
        ];
        for (label, response, want) in cases {
            for strict in [false, true] {
                let (addr, log) = spawn_scripted_responder(vec![ScriptedRoute {
                    method: "POST",
                    path_pattern: "/repos/o/r/pulls",
                    response,
                    times: None,
                }]);
                let got = github_pull_request_repo_check_at(
                    &format!("http://{addr}/repos/o/r"),
                    &GithubRepoProbe {
                        owner: "o",
                        repo: "r",
                        token: Some("github_pat_fork_only"),
                        policy: &fast_retry(),
                        deadline: None,
                        strict,
                    },
                    anodizer_core::test_helpers::test_logger(),
                );
                let requests = log.lock().unwrap().clone();
                let request = requests
                    .first()
                    .unwrap_or_else(|| panic!("{label}: no request"));
                assert_eq!(request.method, "POST", "{label}");
                assert_eq!(request.path, "/repos/o/r/pulls", "{label}");
                assert_eq!(
                    request.body, "{}",
                    "{label}: the body names no head or base"
                );
                assert_eq!(
                    request.header("Authorization"),
                    Some("Bearer github_pat_fork_only"),
                    "{label}"
                );
                match (&want, &got) {
                    (Want::Pass, PreflightCheck::Pass) => {}
                    (Want::Blocker(needles), PreflightCheck::Blocker(m)) => {
                        for needle in *needles {
                            assert!(m.contains(needle), "{label}: {m:?} lacks {needle:?}");
                        }
                    }
                    (Want::Indeterminate, PreflightCheck::Warning(m)) if !strict => {
                        assert!(m.contains("could not check"), "{label}: {m}");
                    }
                    (Want::Indeterminate, PreflightCheck::Blocker(m)) if strict => {
                        assert!(m.contains("could not check"), "{label}: {m}");
                    }
                    _ => panic!("{label} (strict {strict}): got {got:?}"),
                }
            }
        }
    }

    /// Every publisher whose pull request goes through
    /// [`github_repo_config_check`] probes the pull request with the token
    /// it opens it with, even when that is the push token that just passed
    /// the push probe: winget's upstream index and a tap opening its pull
    /// request on itself (`pull_request.enabled`) alike.
    #[test]
    fn a_push_token_that_may_not_open_the_pull_request_is_a_blocker() {
        use anodizer_core::config::{PullRequestConfig, RepositoryConfig};
        use anodizer_core::test_helpers::TestContextBuilder;
        use anodizer_core::test_helpers::scripted_responder::{
            ScriptedRoute, spawn_scripted_responder,
        };
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let push_ok = leak("200 OK", "", r#"{"permissions":{"push":true}}"#);
        struct Shape {
            label: &'static str,
            fork: &'static str,
            pull_request: Option<PullRequestConfig>,
            upstream: Option<(&'static str, &'static str)>,
            pr_path: &'static str,
        }
        let shapes = [
            Shape {
                label: "winget upstream index",
                fork: "winget-pkgs",
                pull_request: None,
                upstream: Some(("microsoft", "winget-pkgs")),
                pr_path: "/repos/microsoft/winget-pkgs/pulls",
            },
            Shape {
                label: "tap with pull_request.enabled",
                fork: "homebrew-tap",
                pull_request: Some(PullRequestConfig {
                    enabled: Some(true),
                    ..Default::default()
                }),
                upstream: None,
                pr_path: "/repos/acme/homebrew-tap/pulls",
            },
        ];
        for shape in shapes {
            for (pr_response, denied) in [
                (leak("403 Forbidden", "", DENIED_BODY), true),
                (
                    leak("422 Unprocessable Entity", "", UNPROCESSABLE_BODY),
                    false,
                ),
            ] {
                let fork_path: &'static str =
                    Box::leak(format!("/repos/acme/{}", shape.fork).into_boxed_str());
                let (addr, log) = spawn_scripted_responder(vec![
                    ScriptedRoute {
                        method: "GET",
                        path_pattern: fork_path,
                        response: push_ok,
                        times: None,
                    },
                    ScriptedRoute {
                        method: "POST",
                        path_pattern: shape.pr_path,
                        response: pr_response,
                        times: None,
                    },
                ]);
                let ctx = TestContextBuilder::new()
                    .sealed_env()
                    .env("ANODIZER_GITHUB_API_BASE", format!("http://{addr}"))
                    .env("WINGET_PKGS_TOKEN", "github_pat_fork_only")
                    .build();
                let repo = RepositoryConfig {
                    owner: Some("acme".to_string()),
                    name: Some(shape.fork.to_string()),
                    pull_request: shape.pull_request.clone(),
                    ..Default::default()
                };
                let got = github_repo_config_check(
                    &ctx,
                    Some(&repo),
                    match shape.upstream {
                        Some(upstream) => RepoHome::PublicIndex {
                            upstream: Some(upstream),
                        },
                        None => RepoHome::Configured(None),
                    },
                    "WINGET_PKGS_TOKEN",
                    &fast_retry(),
                );
                let label = shape.label;
                let pr_probe = log
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|r| r.method == "POST" && r.path == shape.pr_path)
                    .cloned()
                    .unwrap_or_else(|| panic!("{label}: no pull request probe"));
                assert_eq!(
                    pr_probe.header("Authorization"),
                    Some("Bearer github_pat_fork_only"),
                    "{label}: the probe uses the token the pull request opens with"
                );
                match (denied, &got) {
                    (true, PreflightCheck::Blocker(m)) => {
                        assert!(m.contains("repository.pull_request.token"), "{label}: {m}")
                    }
                    (false, PreflightCheck::Pass) => {}
                    _ => panic!("{label} (denied {denied}): got {got:?}"),
                }
            }
        }
    }
}
