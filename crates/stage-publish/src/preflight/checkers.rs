use anodizer_core::context::Context;
use anodizer_core::http::blocking_client;
use anodizer_core::log::StageLogger;
use anodizer_core::preflight::{PreflightEntry, PreflightReport, PublisherState};
use anodizer_core::retry::{RetryLog, RetryPolicy, SuccessClass, retry_http_blocking_deadline};
use anyhow::Result;
use std::time::Duration;

use crate::util;

use super::*;

/// The AUR host the package-state probe queries.
const AUR_RPC_BASE: &str = "https://aur.archlinux.org";

/// Abstraction over a single publisher's state query so tests can inject
/// mock implementations without touching the network.
pub trait PreflightChecker: Send + Sync {
    /// Human-readable publisher name used in report entries.
    fn publisher_name(&self) -> &str;
    /// Query the remote registry for `package` at `version`. `log` shows the
    /// per-attempt retry warns from the underlying HTTP probes.
    fn check(&self, package: &str, version: &str, log: &StageLogger) -> PublisherState;
}

// crates.io checker

pub struct CargoCratesIo {
    policy: RetryPolicy,
    deadline: Option<std::time::Instant>,
}

impl CargoCratesIo {
    pub fn new(policy: RetryPolicy, deadline: Option<std::time::Instant>) -> Self {
        Self { policy, deadline }
    }
}

impl PreflightChecker for CargoCratesIo {
    fn publisher_name(&self) -> &str {
        "cargo"
    }

    fn check(&self, package: &str, version: &str, log: &StageLogger) -> PublisherState {
        let url = crate::cargo::sparse_index_url(package);
        match query_crates_io(&url, package, version, &self.policy, self.deadline, log) {
            Ok(true) => PublisherState::Published,
            Ok(false) => PublisherState::Clean,
            Err(e) => PublisherState::Unknown {
                reason: format!("{e:#}"),
            },
        }
    }
}

/// Returns `Ok(true)` when the version is in the sparse index, `Ok(false)`
/// when it is absent (including 404 = crate never published).
pub(super) fn query_crates_io(
    url: &str,
    crate_name: &str,
    version: &str,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &StageLogger,
) -> Result<bool> {
    let client = blocking_client(Duration::from_secs(10))?;
    let label = format!("preflight: crates.io index for '{}'", crate_name);
    let result = retry_http_blocking_deadline(
        RetryLog::new(&label, log),
        policy,
        deadline,
        SuccessClass::Strict,
        |_| client.get(url).send(),
        |status, body| {
            format!(
                "preflight: crates.io index returned {} for '{}': {}",
                status,
                crate_name,
                anodizer_core::redact::redact_bearer_tokens(body)
            )
        },
    );

    let (_status, body) = match result {
        Ok(pair) => pair,
        Err(err) => {
            // 404 → crate has never been published.
            let status_code = anodizer_core::retry::http_status(&err);
            if status_code == 404 {
                return Ok(false);
            }
            return Err(err);
        }
    };

    // Sparse index body is JSON-lines: look for a line with `"vers":"<version>"`.
    let present = body.lines().any(|line| {
        serde_json::from_str::<serde_json::Value>(line)
            .ok()
            .and_then(|v| v.get("vers").and_then(|v| v.as_str()).map(str::to_string))
            .is_some_and(|v| v == version)
    });
    Ok(present)
}

// Chocolatey checker

pub struct Chocolatey {
    source: String,
    policy: RetryPolicy,
    deadline: Option<std::time::Instant>,
}

impl Chocolatey {
    pub fn new(source: String, policy: RetryPolicy, deadline: Option<std::time::Instant>) -> Self {
        Self {
            source,
            policy,
            deadline,
        }
    }
}

impl PreflightChecker for Chocolatey {
    fn publisher_name(&self) -> &str {
        "chocolatey"
    }

    fn check(&self, package: &str, version: &str, log: &StageLogger) -> PublisherState {
        use crate::chocolatey::package::{FeedHashResult, classify_moderation, package_feed_hash};

        match package_feed_hash(
            &self.source,
            package,
            version,
            &self.policy,
            self.deadline,
            log,
        ) {
            FeedHashResult::Present {
                status,
                is_approved,
                ..
            } => {
                // Moderation discriminator is `<d:PackageStatus>` (with
                // `<d:IsApproved>` as fallback). The community feed does
                // NOT emit `<d:Listed>`, so any state machine keyed on it
                // is dead code.
                let (reason, in_moderation) = classify_moderation(status.as_deref(), is_approved);
                if in_moderation {
                    PublisherState::InModeration {
                        reason: reason.to_string(),
                    }
                } else {
                    PublisherState::Published
                }
            }
            FeedHashResult::PresentNoHash => {
                // Version exists but hash unreadable — treat as published.
                PublisherState::Published
            }
            FeedHashResult::Absent => PublisherState::Clean,
        }
    }
}

// WinGet checker

pub struct Winget {
    /// GitHub personal-access token (or `ANODIZER_GITHUB_TOKEN`).
    token: Option<String>,
    policy: RetryPolicy,
    deadline: Option<std::time::Instant>,
}

impl Winget {
    pub fn new(
        token: Option<String>,
        policy: RetryPolicy,
        deadline: Option<std::time::Instant>,
    ) -> Self {
        Self {
            token,
            policy,
            deadline,
        }
    }
}

impl PreflightChecker for Winget {
    fn publisher_name(&self) -> &str {
        "winget"
    }

    fn check(&self, package: &str, version: &str, log: &StageLogger) -> PublisherState {
        // Search for an open PR in microsoft/winget-pkgs whose title contains
        // `<PackageIdentifier> <version>`. anodizer's convention is to title
        // the PR `"New version: <PackageIdentifier> version <Version>"`, but
        // GitHub's `in:title` matches words independently so the query
        // works for any title that mentions both tokens.
        // The checker trait carries no env plumbing, so the base resolves
        // against the process env; winget-pkgs is a public github.com index.
        let api_base =
            anodizer_core::github_host::public_index_api_base(&anodizer_core::ProcessEnvSource);
        match query_open_version_pr(
            &OpenPrQuery {
                publisher: self.publisher_name(),
                api_base: &api_base,
                expect_title: None,
                upstream_owner: "microsoft",
                upstream_repo: "winget-pkgs",
                package,
                version,
            },
            self.token.as_deref(),
            &self.policy,
            self.deadline,
            log,
        ) {
            Ok(OpenPrLookup::Found(url)) => PublisherState::PRPending(url),
            Ok(OpenPrLookup::NotFound) => PublisherState::Clean,
            Ok(OpenPrLookup::ItemWithoutUrl) => PublisherState::Unknown {
                reason: "winget search response missing html_url".into(),
            },
            Err(e) => PublisherState::Unknown {
                reason: format!("{e:#}"),
            },
        }
    }
}

/// Three-way result for an open-PR lookup so the caller can distinguish
/// "no PR" from "PR row returned but `html_url` was missing" — the second
/// case used to fall back to the listing URL, which is not a PR.
#[derive(Debug)]
pub(crate) enum OpenPrLookup {
    Found(String),
    NotFound,
    ItemWithoutUrl,
}

/// Coordinates of an open-PR probe against an upstream index repository:
/// "is there an open PR in `<upstream_owner>/<upstream_repo>` whose title
/// mentions both `<package>` and `<version>`?"
pub(crate) struct OpenPrQuery<'a> {
    /// Publisher name for log lines and error text. The probe is shared by
    /// winget, homebrew, homebrew-core, scoop, nix and krew, so a hard-coded
    /// label would misattribute every failure to whichever one it was
    /// written for.
    pub publisher: &'a str,
    /// The API base the upstream lives on: github.com's for a public index
    /// (winget-pkgs, krew-index, homebrew-core), the configured
    /// `github_urls.api` for a tap, bucket or nix repository of the user's own.
    pub api_base: &'a str,
    pub upstream_owner: &'a str,
    pub upstream_repo: &'a str,
    pub package: &'a str,
    pub version: &'a str,
    /// When set, a candidate row counts only if its title matches this
    /// string EXACTLY. GitHub's `in:title` matches words independently, so
    /// a `foo` + `1.2.3` query also hits a sibling crate's "Update foo-cli
    /// to 1.2.3" in a shared tap — tolerable for a warn-level preflight,
    /// but a decision to SKIP a publisher must not be satisfiable by some
    /// other package's PR. Callers that skip on a hit pass the exact title
    /// their own submitter would open.
    pub expect_title: Option<&'a str>,
}

/// Query the GitHub search API for open PRs matching an [`OpenPrQuery`].
///
/// Verified API shape (2026-05-13 against live PR #373590,
/// `TJSmith.Anodizer 0.2.0`): the JSON has `total_count: u64`,
/// `items: [{ html_url, title, state, ... }]`. GitHub's `in:title` operator
/// matches words independently, so a query containing `<package>` +
/// `<version>` finds the PR regardless of the exact title wording — the same
/// probe serves winget's `"New version: <id> version <v>"`, homebrew's
/// `"Update <formula> formula to <v>"`, scoop/nix/krew's equivalents.
pub(crate) fn query_open_version_pr(
    query: &OpenPrQuery<'_>,
    token: Option<&str>,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &StageLogger,
) -> Result<OpenPrLookup> {
    let q = format!(
        "repo:{}/{} is:pr is:open {} {} in:title",
        query.upstream_owner, query.upstream_repo, query.package, query.version
    );
    let encoded = anodizer_core::url::percent_encode_unreserved(&q);
    let base = query.api_base;
    let url = format!("{base}/search/issues?q={encoded}&per_page={SEARCH_PAGE_SIZE}");
    query_open_version_pr_at(
        query.publisher,
        query.expect_title,
        &url,
        token,
        policy,
        deadline,
        log,
    )
}

/// Query the GitHub search API for a MERGED pull request whose title is
/// exactly `query.expect_title`: the submitter's own PR for this version
/// already put the manifest on the upstream's default branch, so a re-run
/// rendering different bytes (a homepage derived another way) must not open
/// a second PR for a version the index already holds. A query with no exact
/// title finds nothing, since a word-level hit could be another package's PR.
pub(crate) fn query_merged_version_pr(
    query: &OpenPrQuery<'_>,
    token: Option<&str>,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &StageLogger,
) -> Result<OpenPrLookup> {
    if query.expect_title.is_none() {
        return Ok(OpenPrLookup::NotFound);
    }
    let q = format!(
        "repo:{}/{} is:pr is:merged {} {} in:title",
        query.upstream_owner, query.upstream_repo, query.package, query.version
    );
    let encoded = anodizer_core::url::percent_encode_unreserved(&q);
    let url = format!(
        "{}/search/issues?q={encoded}&per_page={SEARCH_PAGE_SIZE}",
        query.api_base
    );
    query_open_version_pr_at(
        query.publisher,
        query.expect_title,
        &url,
        token,
        policy,
        deadline,
        log,
    )
}

/// Rows asked for per search page: the most GitHub serves, so a query that
/// reaches [`SEARCH_RESULT_CAP`] takes 10 requests, inside the search API's
/// 30 requests a minute. A smaller page would also let unrelated rows the
/// word-level query matched push an exact title onto a later page.
pub(crate) const SEARCH_PAGE_SIZE: u64 = 100;

/// The search API serves at most this many results across all pages.
pub(crate) const SEARCH_RESULT_CAP: u64 = 1000;

/// Variant of [`query_open_version_pr`] that takes a pre-built URL. Sole call
/// site for the HTTP+parse plumbing — exposed so tests can substitute a local
/// mock-server URL while still exercising the retry / parse pipeline
/// end-to-end.
#[allow(clippy::too_many_arguments)]
pub(super) fn query_open_version_pr_at(
    publisher: &str,
    expect_title: Option<&str>,
    url: &str,
    token: Option<&str>,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &StageLogger,
) -> Result<OpenPrLookup> {
    let client = blocking_client(Duration::from_secs(15))?;
    let mut seen: u64 = 0;
    let mut page: u32 = 0;
    loop {
        page += 1;
        let page_url = if page == 1 {
            url.to_string()
        } else {
            let sep = if url.contains('?') { '&' } else { '?' };
            format!("{url}{sep}page={page}")
        };
        let v = search_page(&client, publisher, &page_url, token, policy, deadline, log)?;
        let total = v.get("total_count").and_then(|n| n.as_u64()).unwrap_or(0);
        let items = v
            .get("items")
            .and_then(|i| i.as_array())
            .map(Vec::as_slice)
            .unwrap_or_default();
        let row = match expect_title {
            // No exact title to hold the row to: the caller only warns on a
            // hit, so the first row the word-level query matched is enough.
            None => items.first(),
            Some(want) => items
                .iter()
                .find(|row| row.get("title").and_then(|t| t.as_str()) == Some(want)),
        };
        if let Some(row) = row {
            // A row without html_url is its own outcome so the caller flags
            // it as Unknown rather than inventing a listing-page URL.
            return Ok(match row.get("html_url").and_then(|u| u.as_str()) {
                Some(u) => OpenPrLookup::Found(u.to_string()),
                None => OpenPrLookup::ItemWithoutUrl,
            });
        }
        // GitHub sets incomplete_results when the search timed out before
        // reading every match, so a miss on such a page proves nothing.
        if v.get("incomplete_results").and_then(|b| b.as_bool()) == Some(true) {
            anyhow::bail!(
                "{publisher} PR search returned incomplete results; cannot tell whether the pull request exists"
            );
        }
        seen += items.len() as u64;
        if expect_title.is_none() || items.is_empty() || seen >= total {
            return Ok(OpenPrLookup::NotFound);
        }
        if seen >= SEARCH_RESULT_CAP {
            anyhow::bail!(
                // not-a-credential: the search API's match count, a number
                "{publisher} PR search matched {total} pull requests, more than the {SEARCH_RESULT_CAP} the search API returns; cannot tell whether the pull request exists"
            );
        }
    }
}

/// One page of a GitHub issue search, parsed. A refused query (422) is an
/// error like any other failure: the caller cannot read it as "no pull
/// request", since a search that did not run proves nothing.
fn search_page(
    client: &reqwest::blocking::Client,
    publisher: &str,
    url: &str,
    token: Option<&str>,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &StageLogger,
) -> Result<serde_json::Value> {
    let client = client.clone();
    let token_clone = token.map(str::to_string);
    let url_clone = url.to_string();
    let label = format!("preflight: {publisher} PR search ({url})");
    let result = retry_http_blocking_deadline(
        RetryLog::new(&label, log),
        policy,
        deadline,
        SuccessClass::Strict,
        move |_| {
            let mut b = client
                .get(&url_clone)
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28");
            if let Some(ref tok) = token_clone
                && !tok.is_empty()
            {
                b = b.header("Authorization", format!("Bearer {}", tok));
            }
            b.send()
        },
        |status, body| {
            let body = anodizer_core::redact::redact_bearer_tokens(body);
            match refusal_message(status, &body) {
                Some(why) => {
                    format!("preflight: GitHub refused the {publisher} PR search ({status}): {why}")
                }
                None => format!(
                    "preflight: GitHub search API returned {status} for {publisher} PR check: {body}"
                ),
            }
        },
    );

    let (_status, body) = result?;
    // Malformed JSON is an error so the caller maps it to Unknown: read as
    // `Null` it would be indistinguishable from "no PR".
    serde_json::from_str(&body)
        .map_err(|e| anyhow::anyhow!("malformed {} PR search response: {}", publisher, e))
}

/// GitHub's own words for a refused search (422): the top-level `message`
/// and each `errors[].message`, which name the cause (a `repo:` the token
/// cannot see reads "The listed users and repositories cannot be
/// searched…").
fn refusal_message(status: reqwest::StatusCode, body: &str) -> Option<String> {
    if status != reqwest::StatusCode::UNPROCESSABLE_ENTITY {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let text = |m: &serde_json::Value| {
        m.get("message")
            .and_then(|m| m.as_str())
            .map(str::to_string)
    };
    let mut parts: Vec<String> = text(&v).into_iter().collect();
    if let Some(errors) = v.get("errors").and_then(|e| e.as_array()) {
        parts.extend(errors.iter().filter_map(text));
    }
    (!parts.is_empty()).then(|| parts.join(": "))
}

// AUR checker

pub struct Aur {
    policy: RetryPolicy,
    deadline: Option<std::time::Instant>,
}

impl Aur {
    pub fn new(policy: RetryPolicy, deadline: Option<std::time::Instant>) -> Self {
        Self { policy, deadline }
    }
}

impl PreflightChecker for Aur {
    fn publisher_name(&self) -> &str {
        "aur"
    }

    fn check(&self, package: &str, version: &str, log: &StageLogger) -> PublisherState {
        match query_aur_rpc(package, version, &self.policy, self.deadline, log) {
            // AUR allows the same version to be re-pushed (it's a git push to
            // the AUR repo), so the row's existence is informational rather
            // than a blocker. Report as Unknown with a reason so the report
            // is honest about it instead of pretending the version is sealed.
            Ok(true) => PublisherState::Unknown {
                reason: "AUR is informational — overwritable on republish".into(),
            },
            Ok(false) => PublisherState::Clean,
            Err(e) => PublisherState::Unknown {
                reason: format!("{e:#}"),
            },
        }
    }
}

/// Returns `Ok(true)` when the AUR RPC v5 reports the package at `version`.
///
/// Verified API shape (2026-05-13 against live `yay` package): the JSON has
/// `resultcount: u64`, `type: "multiinfo"`, `version: 5`,
/// `results: [{ Name, Version, Maintainer, ... }]`. The `Version` field
/// uses the `<pkgver>-<pkgrel>` format (e.g. `"12.5.7-1"`), so a parser
/// looking for the semver alone must accept both an exact match and a
/// `<pkgver>-` prefix. `version` is the release version, asked about in the
/// pkgver the publisher writes ([`crate::aur::aur_pkgver`]).
pub(super) fn query_aur_rpc(
    package: &str,
    version: &str,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &StageLogger,
) -> Result<bool> {
    let url = format!("{}/rpc/v5/info?arg[]={}", aur_rpc_base(), package);
    query_aur_rpc_at(&url, version, policy, deadline, log)
}

/// The AUR web base the RPC probe is built on. A test that drives the binary
/// points it at a local responder through `ANODIZER_TEST_AUR_RPC_BASE`,
/// honored only under `ANODIZE_TEST_HARNESS=1` as the crates.io index base
/// is, so no production run can point the probe elsewhere.
fn aur_rpc_base() -> String {
    match std::env::var("ANODIZER_TEST_AUR_RPC_BASE") {
        Ok(base) if std::env::var("ANODIZE_TEST_HARNESS").as_deref() == Ok("1") => {
            base.trim_end_matches('/').to_string()
        }
        _ => AUR_RPC_BASE.to_string(),
    }
}

/// Variant of [`query_aur_rpc`] that takes a pre-built URL. Sole call site
/// for the HTTP+parse plumbing — exposed so tests can substitute a local
/// mock-server URL while still exercising the retry / parse pipeline
/// end-to-end.
pub(super) fn query_aur_rpc_at(
    url: &str,
    version: &str,
    policy: &RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &StageLogger,
) -> Result<bool> {
    let client = blocking_client(Duration::from_secs(10))?;
    let label = format!("preflight: AUR RPC ({})", url);
    let url_clone = url.to_string();
    let result = retry_http_blocking_deadline(
        RetryLog::new(&label, log),
        policy,
        deadline,
        SuccessClass::Strict,
        move |_| client.get(&url_clone).send(),
        |status, body| format!("preflight: AUR RPC returned {}: {}", status, body),
    );

    let body = match result {
        Ok((_status, body)) => body,
        Err(err) => {
            let status_code = anodizer_core::retry::http_status(&err);
            if status_code == 404 {
                return Ok(false);
            }
            return Err(err);
        }
    };

    // Report malformed JSON as a typed error so the caller maps it to
    // Unknown — silently coalescing to `Null` makes a corrupted response
    // indistinguishable from "no results" (Clean).
    let v: serde_json::Value = serde_json::from_str(&body)
        .map_err(|e| anyhow::anyhow!("malformed AUR RPC response: {}", e))?;
    let pkgver = crate::aur::aur_pkgver(version);
    let found_version = v
        .get("results")
        .and_then(|r| r.as_array())
        .and_then(|arr| arr.first())
        .and_then(|pkg| pkg.get("Version"))
        .and_then(|v| v.as_str())
        .is_some_and(|v| v == pkgver || v.starts_with(&format!("{pkgver}-")));

    Ok(found_version)
}

// run_preflight — orchestrates all enabled checkers

/// Per-publisher checker construction. Production code uses
/// [`RealCheckerFactory`] (which builds the real network-hitting checkers);
/// tests inject a mock factory that returns canned `PublisherState`s
/// without touching the network.
///
/// Every method takes the invocation's wall-clock retry budget alongside the
/// attempt policy, so a checker's probe stops when the budget is spent rather
/// than running the full ladder against a wedged registry.
pub trait CheckerFactory {
    fn cargo(
        &self,
        policy: RetryPolicy,
        deadline: Option<std::time::Instant>,
    ) -> Box<dyn PreflightChecker>;
    fn chocolatey(
        &self,
        source: String,
        policy: RetryPolicy,
        deadline: Option<std::time::Instant>,
    ) -> Box<dyn PreflightChecker>;
    fn winget(
        &self,
        token: Option<String>,
        policy: RetryPolicy,
        deadline: Option<std::time::Instant>,
    ) -> Box<dyn PreflightChecker>;
    fn aur(
        &self,
        policy: RetryPolicy,
        deadline: Option<std::time::Instant>,
    ) -> Box<dyn PreflightChecker>;
}

/// Production factory — wires up the real HTTP-driven checkers.
pub struct RealCheckerFactory;

impl CheckerFactory for RealCheckerFactory {
    fn cargo(
        &self,
        policy: RetryPolicy,
        deadline: Option<std::time::Instant>,
    ) -> Box<dyn PreflightChecker> {
        Box::new(CargoCratesIo::new(policy, deadline))
    }
    fn chocolatey(
        &self,
        source: String,
        policy: RetryPolicy,
        deadline: Option<std::time::Instant>,
    ) -> Box<dyn PreflightChecker> {
        Box::new(Chocolatey::new(source, policy, deadline))
    }
    fn winget(
        &self,
        token: Option<String>,
        policy: RetryPolicy,
        deadline: Option<std::time::Instant>,
    ) -> Box<dyn PreflightChecker> {
        Box::new(Winget::new(token, policy, deadline))
    }
    fn aur(
        &self,
        policy: RetryPolicy,
        deadline: Option<std::time::Instant>,
    ) -> Box<dyn PreflightChecker> {
        Box::new(Aur::new(policy, deadline))
    }
}

/// Run all enabled one-way-door publisher checks and return an aggregated
/// [`PreflightReport`].
///
/// Checkers run sequentially. Each checker is only constructed when the
/// corresponding publisher is configured for at least one selected crate.
pub fn run_preflight(ctx: &mut Context, log: &StageLogger) -> Result<PreflightReport> {
    // Production entry point: wires the REAL `cargo publish --dry-run` spawn
    // for the publish-simulation preflight.
    let limit = ctx.config.preflight.cargo_dry_run_limit();
    let dry_run_runner = |crates: &[String]| run_cargo_dry_run(crates, log, &limit);
    run_preflight_inner(ctx, log, &RealCheckerFactory, &dry_run_runner, true)
}

/// [`run_preflight`] with the checker construction injected — exposed so
/// tests can drive the orchestration without spawning HTTP servers.
///
/// The publish-simulation dry-run runner is a NO-OP here: this hook exists for
/// publisher-state / rollback-scope tests, none of which configure real
/// workspace crates, so spawning `cargo publish --dry-run` would only produce
/// spurious "package ID did not match" noise. Tests that target the simulation
/// drive `run_cargo_publish_simulation_with` directly with an injected index
/// query + runner.
pub fn run_preflight_with_factory(
    ctx: &mut Context,
    log: &StageLogger,
    factory: &dyn CheckerFactory,
) -> Result<PreflightReport> {
    run_preflight_inner(ctx, log, factory, &noop_dry_run_runner, false)
}

/// A dry-run runner that never spawns and always reports the simulation
/// unavailable, so the caller degrades to the index-only partial-publish
/// check (which contributes no blocker on a clean/single-crate fixture).
/// Used by every preflight entry point except the production [`run_preflight`].
pub(super) fn noop_dry_run_runner(_crates: &[String]) -> DryRunOutcome {
    DryRunOutcome::Unavailable("dry-run simulation disabled in this preflight path".into())
}

/// The single orchestrator behind every `run_preflight*` entry point. Threads
/// the checker factory AND the publish-simulation dry-run runner so each is
/// independently injectable. Production wires the real implementations; tests
/// wire stubs (no-op runner by default — see the `*_with_factory*` wrappers).
fn run_preflight_inner(
    ctx: &mut Context,
    log: &StageLogger,
    factory: &dyn CheckerFactory,
    dry_run_runner: &DryRunRunner<'_>,
    live_publisher_preflight: bool,
) -> Result<PreflightReport> {
    let mut report = PreflightReport::new();
    // Pre-publish state queries are an advisory gate, not a write that must
    // succeed; the shallow probe policy keeps a wedged endpoint from stalling the
    // gate across every configured publisher (the prod ladder is ~27min worst
    // case). Per-request HTTP timeouts still bound each attempt.
    let policy = RetryPolicy::PREFLIGHT;
    // One wall-clock budget for the whole gate: a wedged registry probed for
    // several crates must not spend `retry.max_elapsed` once per crate.
    let deadline = ctx.retry_deadline();
    let version = ctx.version();

    // Visit every crate in the universe and collect per-publisher entries.
    let crates = ctx.config.crate_universe();
    let selected = &ctx.options.selected_crates;

    // A publisher deselected by `--skip` / `--publishers` will not run this
    // invocation, so its one-way-door state is irrelevant — probing it gates
    // the release on an upstream transition the run never makes. The canonical
    // case: the GH-hosted `publish-npm` job runs `--publish-only --publishers
    // npm`, and the winget PR that the SAME release's `Publish Release` job
    // opened minutes earlier is still pending; without this guard the npm job
    // blocks on `winget (pr-pending)` — a door it does not touch. Mirrors the
    // identical `publisher_deselected` filter the rollback-scope gate applies.
    // A crate its workspace's `skip:` leaves out of a publisher is not
    // probed for it either, as the publish stage leaves it out.
    let probe = |crate_name: &str, name: &str| {
        !ctx.publisher_deselected(name)
            && anodizer_core::crate_scope::publisher_leaves_out(ctx, crate_name, name).is_none()
    };

    for krate in &crates {
        if !anodizer_core::config::crate_is_selected(selected, &krate.name) {
            continue;
        }
        let publish = match krate.publish.as_ref() {
            Some(p) => p,
            None => continue,
        };
        // A per-crate workspace releases each crate at its own version.
        let version = ctx
            .planned_crate_versions
            .get(&krate.name)
            .cloned()
            .unwrap_or_else(|| version.clone());

        // cargo
        if publish.cargo.is_some() && probe(&krate.name, "cargo") {
            // crates.io and the Chocolatey feed answer for the normalized
            // version (`2024.1.15` for a tag `v2024.01.15`); winget and AUR
            // keep the version as the manifests write it.
            let version = anodizer_core::git::normalized_version(&version);
            log.verbose(&format!("checking cargo for '{}@{}'", krate.name, version));
            let checker = factory.cargo(policy, deadline);
            let state = checker.check(&krate.name, &version, log);
            report.push(PreflightEntry {
                publisher: checker.publisher_name().to_string(),
                package: krate.name.clone(),
                version: version.clone(),
                state,
            });
        }

        // chocolatey
        if let Some(ref choco_cfg) = publish.chocolatey
            && probe(&krate.name, "chocolatey")
        {
            let source = choco_cfg
                .source_repo
                .as_deref()
                .unwrap_or(crate::chocolatey::COMMUNITY_PUSH_SOURCE)
                .to_string();
            let pkg_name = choco_cfg.name.as_deref().unwrap_or(&krate.name).to_string();
            let version = anodizer_core::git::normalized_version(&version);
            log.verbose(&format!(
                "checking chocolatey for '{}@{}'",
                pkg_name, version
            ));
            let checker = factory.chocolatey(source, policy, deadline);
            let state = checker.check(&pkg_name, &version, log);
            report.push(PreflightEntry {
                publisher: checker.publisher_name().to_string(),
                package: pkg_name,
                version: version.clone(),
                state,
            });
        }

        // winget
        if let Some(ref winget_cfg) = publish.winget
            && probe(&krate.name, "winget")
        {
            let winget_cfg =
                crate::winget::derive_winget_config(ctx, log, winget_cfg, &krate.name)?;
            let pkg_id = crate::winget::package_identifier_of(&winget_cfg);
            let token = util::resolve_pr_token(
                ctx,
                winget_cfg.repository.as_ref(),
                Some("WINGET_PKGS_TOKEN"),
            )?;
            log.verbose(&format!("checking winget for '{}@{}'", pkg_id, version));
            let checker = factory.winget(token, policy, deadline);
            let state = checker.check(&pkg_id, &version, log);
            report.push(PreflightEntry {
                publisher: checker.publisher_name().to_string(),
                package: pkg_id,
                version: version.clone(),
                state,
            });
        }

        // aur
        if let Some(ref aur_cfg) = publish.aur
            && probe(&krate.name, "aur")
        {
            let pkg_name = aur_cfg
                .name
                .as_deref()
                .map(|n| n.to_string())
                .unwrap_or_else(|| format!("{}-bin", krate.name));
            log.verbose(&format!("checking AUR for '{}@{}'", pkg_name, version));
            let checker = factory.aur(policy, deadline);
            let state = checker.check(&pkg_name, &version, log);
            report.push(PreflightEntry {
                publisher: checker.publisher_name().to_string(),
                package: pkg_name,
                version: version.clone(),
                state,
            });
        }
    }

    run_publisher_preflight_extension(ctx, &mut report, live_publisher_preflight)?;

    run_cargo_publish_simulation(ctx, log, &mut report, factory, dry_run_runner);

    Ok(report)
}
