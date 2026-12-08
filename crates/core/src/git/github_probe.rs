//! Shared GitHub `GET /repos/{owner}/{repo}` reachability + permission probe.
//!
//! Both the publish-stage tap/index preflights and the release-stage
//! github-release preflight need the same network probe: issue the request
//! under the shallow retry policy, read the rate-limit headers (not just the
//! status, so a secondary-rate-limit 403 is separable from an auth 403), and
//! classify the outcome. Only the *severity mapping* of two outcomes differs
//! between callers — a tap that cannot be pushed is a `Warning`, whereas the
//! required github-release target is a `Blocker` — so
//! [`github_repo_push_check`] owns the whole probe→[`PreflightCheck`] mapping
//! (including the `permissions.push` body parse) and each caller supplies
//! only its [`RepoAccessOutcomes`].

use std::ops::ControlFlow;

use crate::PreflightCheck;
use crate::log::StageLogger;
use crate::retry::{RetryLog, RetryPolicy, is_retriable, retry_sync_deadline};

/// Timeout for a single `GET /repos/{owner}/{repo}` preflight probe request.
/// Shared by every probe caller so the release and publish preflights place
/// the same bound on how long an unreachable GitHub can stall a run.
pub const REPO_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// Terminal classification of a single `GET /repos/{owner}/{repo}` probe,
/// carrying enough to distinguish a transient rate-limit 403 from an auth 403.
pub enum RepoProbe {
    /// 2xx — carries the response body for `permissions.push` inspection.
    Body(String),
    /// 404 — repo missing under an otherwise-good token.
    Missing,
    /// 401 / 403 with NO rate-limit signal — the token cannot access the repo.
    AuthDenied,
    /// 429, or a 401 / 403 carrying a rate-limit signal (GitHub returns 403 for
    /// both secondary-rate-limit and auth denial, distinguishable only by the
    /// `Retry-After` / `X-RateLimit-Remaining: 0` headers) — transient.
    RateLimited,
    /// 422 — the request reached validation, so the token was allowed to
    /// make it. A `GET` never answers 422; the empty `POST …/pulls` of the
    /// pull-request probe does when the token may open a pull request there.
    ValidationFailed,
    /// 5xx, an unexpected status, or a transport failure — verdict unknown.
    Inconclusive(String),
}

// A probe outcome is a verdict, not an HTTP response: it carries no wait a
// server asked for, so a retried probe sleeps the policy's backoff.
impl crate::retry::RetryHint for RepoProbe {}

impl std::fmt::Display for RepoProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RepoProbe::Body(_) => f.write_str("probe succeeded"),
            RepoProbe::Missing => f.write_str("repo not found (404)"),
            RepoProbe::AuthDenied => f.write_str("access denied (401/403)"),
            RepoProbe::RateLimited => f.write_str("rate limited"),
            RepoProbe::ValidationFailed => f.write_str("unexpected HTTP 422"),
            RepoProbe::Inconclusive(reason) => f.write_str(reason),
        }
    }
}

/// Whether a GitHub response's headers mark it as rate-limited: a `Retry-After`
/// header (primary or secondary limit) or `X-RateLimit-Remaining: 0`. Header
/// lookups are case-insensitive ([`reqwest::header::HeaderMap`]).
pub fn response_is_rate_limited(headers: &reqwest::header::HeaderMap) -> bool {
    if headers.contains_key("retry-after") {
        return true;
    }
    headers
        .get("x-ratelimit-remaining")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim() == "0")
        .unwrap_or(false)
}

/// Whether an error body matches GitHub's *secondary* rate-limit signature:
/// a 403 / 429 whose `message` mentions "secondary rate limit"
/// (case-insensitive) or whose `documentation_url` points at
/// `secondary-rate-limits`.
///
/// Body-signature detection exists for callers whose HTTP layer does not
/// expose response headers (octocrab's `GitHubError` carries only
/// message / documentation_url / status). Callers that do hold the headers
/// should prefer [`response_is_rate_limited`]. Keeping the signature strings
/// here — next to the header detector — means a GitHub body rewording is a
/// one-place fix for every caller that discriminates 403s.
pub fn is_secondary_rate_limit_signature(
    status: u16,
    message: &str,
    documentation_url: Option<&str>,
) -> bool {
    if status != 403 && status != 429 {
        return false;
    }
    if message.to_lowercase().contains("secondary rate limit") {
        return true;
    }
    documentation_url.is_some_and(|u| u.contains("secondary-rate-limits"))
}

/// Whether an error body marks the response as rate-limited at all
/// (primary quota exhaustion or a secondary limit): any 429, or a 403 whose
/// `message` / `documentation_url` carries a rate-limit signal.
///
/// A 403 with NO rate-limit signal is auth denial — the same default
/// [`github_repo_probe`] applies to header-carrying probes — so callers must
/// fast-fail those instead of sleeping through a rate-limit backoff.
pub fn is_rate_limit_signature(
    status: u16,
    message: &str,
    documentation_url: Option<&str>,
) -> bool {
    if status == 429 {
        return true;
    }
    if status != 403 {
        return false;
    }
    message.to_lowercase().contains("rate limit")
        || documentation_url.is_some_and(|u| u.contains("rate-limit"))
}

/// The two outcomes whose severity + wording genuinely differ between the
/// preflight callers of [`github_repo_push_check`]: an unwritable repo blocks
/// the required github-release target but only warns for a tap/index repo,
/// and the missing/denied wording names what the caller was probing.
///
/// Every other arm of the probe→check mapping (the `permissions.push` parse
/// ladder, the rate-limited / inconclusive / client-build indeterminates —
/// warnings by default, blockers under strict preflight) is shared policy and
/// lives in the mapper itself, so the two preflights cannot drift apart on
/// how the same token+repo is classified.
pub struct RepoAccessOutcomes {
    /// Returned when the probe proves `permissions.push == false`.
    pub push_denied: PreflightCheck,
    /// Returned when the repo 404s or the token is denied access.
    pub missing_or_denied: PreflightCheck,
}

/// One GitHub repo push-probe: the coordinates, the credential, the retry
/// budget (attempt ladder plus the invocation's wall-clock deadline) the
/// probe must stay inside, and the strictness the outcome is graded under.
///
/// They travel as one value because every preflight caller threads the
/// identical set through a base-resolving outer layer down to a
/// `url`-taking inner one, and each field is read by the outcome messages.
#[derive(Clone, Copy)]
pub struct GithubRepoProbe<'a> {
    /// Repository owner (user or org) as it appears in the API path.
    pub owner: &'a str,
    /// Repository name as it appears in the API path.
    pub repo: &'a str,
    /// Bearer credential; `None` (or an empty string) probes unauthenticated.
    pub token: Option<&'a str>,
    /// Attempt ladder for the retriable arms (5xx / transport failures).
    pub policy: &'a RetryPolicy,
    /// The invocation's wall-clock budget; retries stop once it is spent.
    pub deadline: Option<std::time::Instant>,
    /// Strict preflight promotes every indeterminate outcome to a blocker.
    pub strict: bool,
}

/// Probe `GET {url}` and map the outcome onto a [`PreflightCheck`].
///
/// Builds the probe client, runs [`github_repo_probe`], and classifies:
///
/// * 200 + `permissions.push == true` ⇒ `Pass`
/// * 200 + `permissions.push == false` ⇒ `outcomes.push_denied`
/// * 200 + `permissions` absent / unparsable body ⇒ indeterminate —
///   `Warning`, or `Blocker` when `probe.strict`
/// * 404, or 401 / 403 without a rate-limit signal ⇒ `outcomes.missing_or_denied`
/// * 429, or 401 / 403 carrying a rate-limit header ⇒ indeterminate (a
///   transient GitHub rate limit must not abort a release that would
///   otherwise succeed) — `Warning`, or `Blocker` when `probe.strict`
/// * 5xx / transport failure / unexpected status ⇒ indeterminate — `Warning`,
///   or `Blocker` when `probe.strict`
///
/// `url` stays a separate argument from `probe`: it is the one input that
/// differs between a caller's base-resolving layer and its `url`-taking
/// layer, which a unit test points at a local responder.
pub fn github_repo_push_check(
    url: &str,
    probe: &GithubRepoProbe<'_>,
    outcomes: RepoAccessOutcomes,
    log: &StageLogger,
) -> PreflightCheck {
    let GithubRepoProbe {
        owner,
        repo,
        token,
        policy,
        deadline,
        strict,
    } = *probe;
    let client = match crate::http::blocking_client(REPO_PROBE_TIMEOUT) {
        Ok(c) => c,
        Err(e) => {
            return indeterminate_check(
                strict,
                format!(
                    "could not probe {owner}/{repo} write access ({e:#}); verify the repo and token manually"
                ),
            );
        }
    };
    probe_to_push_check(
        github_repo_probe(&client, url, token, policy, deadline, log),
        owner,
        repo,
        outcomes,
        strict,
    )
}

/// Wrap an indeterminate probe outcome (the probe could not reach a verdict)
/// in its effective severity: `Warning` by default so a transient upstream
/// blip cannot abort an otherwise-valid release, `Blocker` under strict
/// preflight (fail-closed).
pub fn indeterminate_check(strict: bool, msg: String) -> PreflightCheck {
    if strict {
        PreflightCheck::Blocker(msg)
    } else {
        PreflightCheck::Warning(msg)
    }
}

/// Pure probe→check mapper backing [`github_repo_push_check`], split out so
/// the classification arms are unit-testable without an HTTP responder.
pub fn probe_to_push_check(
    probe: RepoProbe,
    owner: &str,
    repo: &str,
    outcomes: RepoAccessOutcomes,
    strict: bool,
) -> PreflightCheck {
    match probe {
        RepoProbe::Body(body) => match serde_json::from_str::<serde_json::Value>(&body) {
            Ok(v) => match v.pointer("/permissions/push").and_then(|p| p.as_bool()) {
                Some(true) => PreflightCheck::Pass,
                Some(false) => outcomes.push_denied,
                None => indeterminate_check(
                    strict,
                    format!(
                        "could not determine push access to {owner}/{repo} (no permissions in API \
                         response); verify the token scope manually"
                    ),
                ),
            },
            Err(_) => indeterminate_check(
                strict,
                format!(
                    "could not parse {owner}/{repo} API response; verify the repo and token manually"
                ),
            ),
        },
        RepoProbe::Missing | RepoProbe::AuthDenied => outcomes.missing_or_denied,
        // A secondary-rate-limit 403 has the same status as a refused token;
        // its headers show it clears with time, so it warns, and blocks only
        // under strict preflight.
        RepoProbe::RateLimited => indeterminate_check(
            strict,
            format!(
                "GitHub API rate-limited while probing {owner}/{repo}; could not verify write \
                 access — verify the repo and token manually"
            ),
        ),
        RepoProbe::Inconclusive(_) | RepoProbe::ValidationFailed => indeterminate_check(
            strict,
            format!(
                "could not probe {owner}/{repo} write access ({probe}); verify the repo and token manually"
            ),
        ),
    }
}

/// Run the `GET /repos/{owner}/{repo}` request under the shallow probe policy,
/// reading response headers (not just the status) so a secondary-rate-limit 403
/// is separable from an auth 403. 5xx and retriable transport errors retry
/// within `policy` and stop once `deadline` — the invocation's wall-clock
/// budget — is spent; everything else resolves on the first response.
///
/// `token` is optional: a `Some(non-empty)` value adds the `Authorization`
/// bearer header (an empty string is treated as no token — the unauthenticated
/// read path), so the required-token callers pass `Some(token)` and the
/// best-effort callers can pass `None`.
pub fn github_repo_probe(
    client: &reqwest::blocking::Client,
    url: &str,
    token: Option<&str>,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &StageLogger,
) -> RepoProbe {
    let token = token.filter(|t| !t.is_empty());
    let request = || {
        let b = client
            .get(url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        match token {
            Some(tok) => b.header("Authorization", format!("Bearer {tok}")),
            None => b,
        }
    };
    repo_probe(
        "github repo probe",
        request,
        response_is_rate_limited,
        policy,
        deadline,
        log,
    )
}

/// One forge API `GET` for a repository or project, retried on a 5xx or a
/// retriable connection failure within `deadline`, and classified as a
/// [`RepoProbe`]. `label` names the request in retry lines; `rate_limited`
/// reads the forge's own headers to tell a throttled 401 / 403 from a refused
/// token (a 429 is always a rate limit).
pub fn repo_probe(
    label: &'static str,
    request: impl Fn() -> reqwest::blocking::RequestBuilder,
    rate_limited: impl Fn(&reqwest::header::HeaderMap) -> bool,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &StageLogger,
) -> RepoProbe {
    let rlog = RetryLog::new(label, log);
    let outcome = retry_sync_deadline(rlog, policy, deadline, |_attempt| {
        match request().send() {
            Ok(resp) => {
                let code = resp.status().as_u16();
                // Capture the rate-limit verdict from headers BEFORE `text()`
                // consumes the response.
                let throttled = rate_limited(resp.headers());
                if resp.status().is_success() {
                    Ok(RepoProbe::Body(resp.text().unwrap_or_default()))
                } else if resp.status().is_server_error() {
                    Err(ControlFlow::Continue(RepoProbe::Inconclusive(format!(
                        "HTTP {code}"
                    ))))
                } else if code == 429 || ((code == 403 || code == 401) && throttled) {
                    Ok(RepoProbe::RateLimited)
                } else if code == 404 {
                    Ok(RepoProbe::Missing)
                } else if code == 403 || code == 401 {
                    Ok(RepoProbe::AuthDenied)
                } else if code == 422 {
                    Ok(RepoProbe::ValidationFailed)
                } else {
                    Ok(RepoProbe::Inconclusive(format!("unexpected HTTP {code}")))
                }
            }
            Err(e) => {
                let retriable = is_retriable(&e);
                let msg = format!("network failure: {:#}", crate::http::redacted(e));
                if retriable {
                    Err(ControlFlow::Continue(RepoProbe::Inconclusive(msg)))
                } else {
                    Err(ControlFlow::Break(RepoProbe::Inconclusive(msg)))
                }
            }
        }
    });
    // Both the success and the retries-exhausted arm collapse to the same
    // terminal `RepoProbe`.
    match outcome {
        Ok(p) | Err(p) => p,
    }
}

#[cfg(test)]
mod push_check_tests {
    //! The probe→check mapping, without HTTP. The status and header
    //! classification is tested against local HTTP responders in
    //! `anodizer-stage-release`'s `preflight` tests and in
    //! `crates/cli/tests/preflight_integration.rs`; these cover the severity
    //! and parse rules every caller shares.
    use super::*;

    fn outcomes() -> RepoAccessOutcomes {
        RepoAccessOutcomes {
            push_denied: PreflightCheck::Blocker("push denied".into()),
            missing_or_denied: PreflightCheck::Blocker("missing or denied".into()),
        }
    }

    #[test]
    fn push_true_passes() {
        let probe = RepoProbe::Body(r#"{"permissions":{"push":true}}"#.into());
        assert_eq!(
            probe_to_push_check(probe, "o", "r", outcomes(), false),
            PreflightCheck::Pass
        );
    }

    #[test]
    fn push_false_returns_caller_push_denied() {
        let probe = RepoProbe::Body(r#"{"permissions":{"push":false}}"#.into());
        assert_eq!(
            probe_to_push_check(probe, "o", "r", outcomes(), false),
            PreflightCheck::Blocker("push denied".into())
        );
    }

    #[test]
    fn permissions_absent_warns() {
        let probe = RepoProbe::Body(r#"{"full_name":"o/r"}"#.into());
        match probe_to_push_check(probe, "o", "r", outcomes(), false) {
            PreflightCheck::Warning(msg) => {
                assert!(msg.contains("could not determine push access"), "{msg}")
            }
            other => panic!("expected Warning, got {other:?}"),
        }
    }

    #[test]
    fn unparsable_body_warns() {
        let probe = RepoProbe::Body("not json".into());
        match probe_to_push_check(probe, "o", "r", outcomes(), false) {
            PreflightCheck::Warning(msg) => {
                assert!(msg.contains("could not parse o/r"), "{msg}")
            }
            other => panic!("expected Warning, got {other:?}"),
        }
    }

    #[test]
    fn missing_and_auth_denied_return_caller_outcome() {
        for probe in [RepoProbe::Missing, RepoProbe::AuthDenied] {
            assert_eq!(
                probe_to_push_check(probe, "o", "r", outcomes(), false),
                PreflightCheck::Blocker("missing or denied".into())
            );
        }
    }

    #[test]
    fn rate_limited_warns_never_escalates() {
        match probe_to_push_check(RepoProbe::RateLimited, "o", "r", outcomes(), false) {
            PreflightCheck::Warning(msg) => assert!(msg.contains("rate-limited"), "{msg}"),
            other => panic!("expected Warning, got {other:?}"),
        }
    }

    #[test]
    fn strict_promotes_indeterminate_arms_to_blocker() {
        for probe in [
            RepoProbe::RateLimited,
            RepoProbe::Inconclusive("HTTP 500".into()),
            RepoProbe::Body(r#"{"full_name":"o/r"}"#.into()),
            RepoProbe::Body("not json".into()),
        ] {
            match probe_to_push_check(probe, "o", "r", outcomes(), true) {
                PreflightCheck::Blocker(_) => {}
                other => panic!("strict must promote indeterminate to Blocker, got {other:?}"),
            }
        }
    }

    #[test]
    fn strict_leaves_definitive_arms_unchanged() {
        // Definitive outcomes keep the caller-supplied severity — strict only
        // touches the indeterminate arms.
        let probe = RepoProbe::Body(r#"{"permissions":{"push":true}}"#.into());
        assert_eq!(
            probe_to_push_check(probe, "o", "r", outcomes(), true),
            PreflightCheck::Pass
        );
        assert_eq!(
            probe_to_push_check(RepoProbe::Missing, "o", "r", outcomes(), true),
            PreflightCheck::Blocker("missing or denied".into())
        );
    }

    #[test]
    fn inconclusive_warns_with_reason() {
        let probe = RepoProbe::Inconclusive("HTTP 500".into());
        match probe_to_push_check(probe, "o", "r", outcomes(), false) {
            PreflightCheck::Warning(msg) => assert!(msg.contains("HTTP 500"), "{msg}"),
            other => panic!("expected Warning, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod rate_limit_signature_tests {
    use super::*;

    #[test]
    fn secondary_matches_message_or_doc_url_on_403_and_429() {
        for status in [403u16, 429] {
            assert!(is_secondary_rate_limit_signature(
                status,
                "You have exceeded a secondary rate limit",
                None
            ));
            assert!(is_secondary_rate_limit_signature(
                status,
                "blocked",
                Some("https://docs.github.com/rest/overview#secondary-rate-limits")
            ));
        }
    }

    #[test]
    fn secondary_rejects_other_statuses_and_plain_403() {
        assert!(!is_secondary_rate_limit_signature(
            500,
            "secondary rate limit",
            None
        ));
        assert!(!is_secondary_rate_limit_signature(
            403,
            "Bad credentials",
            Some("https://docs.github.com/rest")
        ));
    }

    #[test]
    fn rate_limit_signature_accepts_any_429() {
        assert!(is_rate_limit_signature(429, "", None));
    }

    #[test]
    fn rate_limit_signature_needs_body_signal_on_403() {
        assert!(is_rate_limit_signature(
            403,
            "API rate limit exceeded for user ID 1",
            None
        ));
        assert!(is_rate_limit_signature(
            403,
            "forbidden",
            Some("https://docs.github.com/rest/overview/rate-limits-for-the-rest-api")
        ));
        // The 403-without-signal case IS auth denial: sleeping through a
        // rate-limit backoff on it hides a hard token failure.
        assert!(!is_rate_limit_signature(
            403,
            "Resource not accessible by integration",
            Some("https://docs.github.com/rest")
        ));
        assert!(!is_rate_limit_signature(401, "rate limit", None));
    }
}
