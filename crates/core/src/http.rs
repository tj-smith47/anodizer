//! HTTP client helpers shared by every stage that talks to a remote.
//!
//! All anodizer HTTP traffic should go through `blocking_client(...)` so that
//! the `User-Agent`, default-roots, and timeout policy stay consistent across
//! publishers, announcers, and the release backends. A client that sends whole
//! files is built by [`UPLOAD_POLICY`], and each upload request sets the
//! deadline [`UploadPolicy::deadline_for`] gives its file.

use std::time::Duration;

use anyhow::{Context as _, Result};

/// Canonical user-agent string sent with every anodizer HTTP request.
///
/// Versioning the UA matters for upstream services that rate-limit or
/// fingerprint by client identity (Discourse, Reddit, GitHub, etc.).
pub const USER_AGENT: &str = concat!("anodizer/", env!("CARGO_PKG_VERSION"));

/// Build a blocking `reqwest::Client` configured with the canonical UA,
/// the requested per-request timeout, and the platform's built-in roots.
pub fn blocking_client(timeout: Duration) -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(timeout)
        .build()
        .context("build blocking HTTP client")
}

/// [`blocking_client`] with redirect-following disabled: a 3xx response is
/// returned to the caller instead of being chased. For probes whose verdict
/// depends on whether a SPECIFIC URL resolves (e.g. a registry version page),
/// silently following a redirect to a different page would misattribute the
/// destination's body to the requested resource.
pub fn blocking_client_no_redirect(timeout: Duration) -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("build blocking HTTP client (no redirects)")
}

/// How a request that carries a whole file is bounded.
///
/// A fixed limit on the whole request cuts a large file on a slow link part
/// way, so an upload is given a deadline that grows with the file:
/// [`deadline_for`](Self::deadline_for) allows `connect`, then the file sent
/// at `min_rate`, then `answer` for the server's reply. A server that takes
/// the file and never answers ends the upload at that deadline.
///
/// The client an upload goes through is built by
/// [`blocking_builder`](Self::blocking_builder) or
/// [`async_builder`](Self::async_builder): connect bounded by `connect`, TCP
/// keepalive probes after `idle` without traffic, and on Linux the
/// connection dropped when sent data stays unacknowledged for `idle`. A
/// request on that client without a deadline of its own, such as an API
/// call beside the upload, keeps the `request_limit` the builder is given.
///
/// ```no_run
/// use anodizer_core::http::UPLOAD_POLICY;
/// # fn f(path: &std::path::Path) -> anyhow::Result<()> {
/// let client = UPLOAD_POLICY
///     .blocking_builder(std::time::Duration::from_secs(60))
///     .build()?;
/// let body = std::fs::read(path)?;
/// client
///     .put("https://example.com/upload")
///     .timeout(UPLOAD_POLICY.deadline_for(body.len() as u64))
///     .body(body)
///     .send()?;
/// # Ok(()) }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploadPolicy {
    /// The longest wait for the connection to open.
    pub connect: Duration,
    /// The time without traffic before keepalive probes start, and the gap
    /// between them; on Linux also how long sent data may stay
    /// unacknowledged before the connection is dropped.
    pub idle: Duration,
    /// The time allowed, after the file is sent, for the server to answer.
    pub answer: Duration,
    /// The slowest transfer rate, in bytes per second, the deadline allows.
    pub min_rate: u64,
}

/// The upload policy every whole-file upload uses: 30 s to connect, the
/// file at 32 KiB/s or faster, 2 minutes for the answer, and a 2 minute
/// idle bound on the connection.
pub const UPLOAD_POLICY: UploadPolicy = UploadPolicy {
    connect: Duration::from_secs(30),
    idle: Duration::from_secs(120),
    answer: Duration::from_secs(120),
    min_rate: 32 * 1024,
};

impl UploadPolicy {
    /// The deadline of a request sending `len` bytes: `connect`, plus `len`
    /// at `min_rate`, plus `answer`.
    pub fn deadline_for(&self, len: u64) -> Duration {
        let sending_ms = (u128::from(len) * 1000).div_ceil(u128::from(self.min_rate.max(1)));
        let sending = Duration::from_millis(u64::try_from(sending_ms).unwrap_or(u64::MAX));
        self.connect
            .saturating_add(sending)
            .saturating_add(self.answer)
    }

    /// A blocking client builder with this policy's connection settings and
    /// `request_limit` on every request that sets no deadline of its own.
    pub fn blocking_builder(&self, request_limit: Duration) -> reqwest::blocking::ClientBuilder {
        let builder = reqwest::blocking::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(request_limit)
            .connect_timeout(self.connect)
            .tcp_keepalive(self.idle)
            .tcp_keepalive_interval(self.idle);
        #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
        let builder = builder.tcp_user_timeout(self.idle);
        builder
    }

    /// The async counterpart of [`blocking_builder`](Self::blocking_builder).
    pub fn async_builder(&self, request_limit: Duration) -> reqwest::ClientBuilder {
        let builder = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(request_limit)
            .connect_timeout(self.connect)
            .tcp_keepalive(self.idle)
            .tcp_keepalive_interval(self.idle);
        #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
        let builder = builder.tcp_user_timeout(self.idle);
        builder
    }
}

/// Async equivalent of `blocking_client`.
pub fn async_client(timeout: Duration) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(timeout)
        .build()
        .context("build async HTTP client")
}

/// Resolve the GitHub REST API base URL through an injected env source.
///
/// Honors the undocumented `ANODIZER_GITHUB_API_BASE` override so unit tests
/// can redirect GitHub REST calls to an in-process responder via a
/// [`MapEnvSource`](crate::MapEnvSource); defaults to the canonical
/// `https://api.github.com` in production where callers pass
/// [`ProcessEnvSource`](crate::ProcessEnvSource) and the var is unset. Any
/// trailing `/` is stripped so callers can unconditionally `format!` with a
/// `/`-prefixed suffix without producing a double slash.
///
/// Every GitHub REST caller (release-stage rate-limit polls, publish-stage
/// default-branch / PR lookups) must resolve its base through this one
/// helper so a single override redirects the whole run to the same host.
pub fn github_api_base<E: crate::EnvSource + ?Sized>(env: &E) -> String {
    let raw = env
        .var("ANODIZER_GITHUB_API_BASE")
        .unwrap_or_else(|| "https://api.github.com".to_string());
    raw.trim_end_matches('/').to_string()
}

/// Like [`github_api_base`], but honoring a configured `github_urls.api`
/// (GitHub Enterprise Server) first.
///
/// Preflight probes and milestone operations must contact the same host the
/// release backend will (see `build_octocrab_client`): probing github.com
/// for a repo that lives on a GHES host false-404s (Blocker for a release
/// that would succeed), or worse, returns a verdict for an unrelated
/// same-named public repo. Precedence: `github_urls.api` >
/// `ANODIZER_GITHUB_API_BASE` > `https://api.github.com`. Any trailing `/`
/// is stripped, as in [`github_api_base`].
pub fn github_api_base_with_config<E: crate::EnvSource + ?Sized>(
    github_urls: Option<&crate::config::GitHubUrlsConfig>,
    env: &E,
) -> String {
    github_urls
        .and_then(|u| u.api.as_deref())
        .map(|api| api.trim_end_matches('/').to_string())
        .unwrap_or_else(|| github_api_base(env))
}

/// Format an HTTP body-read failure as a descriptive placeholder string.
///
/// Used by [`body_of`] / [`body_of_blocking`]: a transport-level
/// read error becomes `"could not read response body: <err>"` rather than
/// silently truncating to `""`. Exposed as a free function so unit tests can
/// check the exact wording without standing up a fault-injecting HTTP server.
pub fn body_read_error_message<E: std::fmt::Display>(err: E) -> String {
    format!("could not read response body: {err}")
}

/// Read an HTTP response body to a `String`, returning a descriptive
/// placeholder on read failure.
///
/// Reads and scrubs an HTTP response body for error reporting after
/// commit `8b77358`: a transport-level read error becomes
/// `"could not read response body: <err>"`. Callers typically pass the
/// resulting text into a larger error context (e.g.
/// `"GitHub API returned 422: {body}"`), so the placeholder still gives a
/// usable diagnostic.
///
/// Use this when the body will be interpolated into a downstream error
/// message; use `resp.text().await?` directly when the caller will
/// propagate the read failure as its own error rather than substituting
/// a placeholder.
pub async fn body_of(resp: reqwest::Response) -> String {
    match resp.text().await {
        Ok(s) => s,
        Err(err) => body_read_error_message(err),
    }
}

/// Blocking analogue of [`body_of`].
///
/// Use this when the body will be interpolated into a downstream error
/// message; use `resp.text()?` directly when the caller will propagate
/// the read failure as its own error rather than substituting a
/// placeholder.
pub fn body_of_blocking(resp: reqwest::blocking::Response) -> String {
    match resp.text() {
        Ok(s) => s,
        Err(err) => body_read_error_message(err),
    }
}

/// Download `url` (blocking, 5-minute timeout) and return the lowercase-hex
/// SHA-256 of its body — the canonical "fetch a release artifact, hash it"
/// helper for publishers that must fill a digest they were not handed (e.g.
/// the homebrew-core formula bump when no `sha256:` override is configured).
///
/// The 5-minute timeout accommodates multi-MB release tarballs; a non-2xx
/// response is a hard error carrying the status and body so the caller need
/// not re-classify.
pub fn sha256_url(url: &str) -> Result<String> {
    use sha2::Digest as _;
    let client = blocking_client(Duration::from_secs(300)).context("build download client")?;
    let resp = client
        .get(url)
        .send()
        .with_context(|| format!("download {url}"))?;
    let status = resp.status();
    if !status.is_success() {
        anyhow::bail!(
            "download {} returned HTTP {}: {}",
            url,
            status,
            body_of_blocking(resp)
        );
    }
    let bytes = resp
        .bytes()
        .with_context(|| format!("read download body from {url}"))?;
    let mut hasher = sha2::Sha256::new();
    hasher.update(&bytes);
    Ok(crate::hashing::hex_lower(&hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::test_helpers::scripted_responder::{
        ScriptedRoute, spawn_scripted_responder_with_delays,
    };

    /// A responder that takes an upload and answers after `delay`.
    fn answering_after(delay: Duration) -> std::net::SocketAddr {
        spawn_scripted_responder_with_delays(vec![(
            ScriptedRoute {
                method: "POST",
                path_pattern: "/upload",
                response: "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n",
                times: None,
            },
            delay,
        )])
        .0
    }

    /// A policy small enough for a test to reach its deadline.
    const SHORT: UploadPolicy = UploadPolicy {
        connect: Duration::from_millis(100),
        idle: Duration::from_secs(1),
        answer: Duration::from_millis(300),
        min_rate: u64::MAX,
    };

    #[test]
    fn the_upload_policy_has_the_documented_bounds() {
        assert_eq!(
            UPLOAD_POLICY,
            UploadPolicy {
                connect: Duration::from_secs(30),
                idle: Duration::from_secs(120),
                answer: Duration::from_secs(120),
                min_rate: 32 * 1024,
            }
        );
        assert_eq!(UPLOAD_POLICY.deadline_for(0), Duration::from_secs(150));
        assert_eq!(
            UPLOAD_POLICY.deadline_for(32 * 1024 * 1024),
            Duration::from_secs(150 + 1024)
        );
        assert_eq!(
            UPLOAD_POLICY.deadline_for(1),
            Duration::from_millis(150_001),
            "a part of a millisecond is rounded up"
        );
        assert_eq!(
            UploadPolicy {
                min_rate: 1,
                ..UPLOAD_POLICY
            }
            .deadline_for(u64::MAX),
            Duration::from_millis(u64::MAX) + Duration::from_secs(150),
            "a sending time past u64 milliseconds stops there instead of overflowing"
        );
    }

    #[test]
    fn an_upload_deadline_outlasts_the_clients_request_limit() {
        let addr = answering_after(Duration::from_millis(450));
        let client = SHORT
            .blocking_builder(Duration::from_millis(200))
            .build()
            .unwrap();
        let body = vec![0u8; 64 * 1024];
        let err = client
            .post(format!("http://{addr}/upload"))
            .body(body.clone())
            .send()
            .expect_err("a request with no deadline keeps the request limit");
        assert!(err.is_timeout(), "{err:?}");
        let deadline = UploadPolicy {
            answer: Duration::from_secs(2),
            ..SHORT
        }
        .deadline_for(body.len() as u64);
        let resp = client
            .post(format!("http://{addr}/upload"))
            .timeout(deadline)
            .body(body)
            .send()
            .expect("the upload deadline replaces the request limit");
        assert_eq!(resp.status().as_u16(), 204);
    }

    #[test]
    fn an_upload_the_server_never_answers_ends_at_its_deadline() {
        let addr = answering_after(Duration::from_secs(30));
        let client = SHORT
            .blocking_builder(Duration::from_secs(30))
            .build()
            .unwrap();
        let started = std::time::Instant::now();
        let err = client
            .post(format!("http://{addr}/upload"))
            .timeout(SHORT.deadline_for(64 * 1024))
            .body(vec![0u8; 64 * 1024])
            .send()
            .expect_err("a server that never answers ends the upload");
        assert!(err.is_timeout(), "{err:?}");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn the_async_builder_applies_the_same_limit_and_deadline() {
        let addr = answering_after(Duration::from_millis(450));
        let client = SHORT
            .async_builder(Duration::from_millis(200))
            .build()
            .unwrap();
        let err = client
            .post(format!("http://{addr}/upload"))
            .body(vec![0u8; 1024])
            .send()
            .await
            .expect_err("a request with no deadline keeps the request limit");
        assert!(err.is_timeout(), "{err:?}");
        let resp = client
            .post(format!("http://{addr}/upload"))
            .timeout(Duration::from_secs(2))
            .body(vec![0u8; 1024])
            .send()
            .await
            .expect("a request deadline replaces the request limit");
        assert_eq!(resp.status().as_u16(), 204);
    }

    #[test]
    fn github_api_base_strips_trailing_slash() {
        let env =
            crate::MapEnvSource::new().with("ANODIZER_GITHUB_API_BASE", "https://example.com/api/");
        assert_eq!(github_api_base(&env), "https://example.com/api");
    }

    #[test]
    fn github_api_base_defaults_when_env_unset() {
        let env = crate::MapEnvSource::new();
        assert_eq!(github_api_base(&env), "https://api.github.com");
    }

    #[test]
    fn github_api_base_with_config_prefers_configured_ghes_api() {
        let urls = crate::config::GitHubUrlsConfig {
            api: Some("https://github.example.com/api/v3/".to_string()),
            ..Default::default()
        };
        let env =
            crate::MapEnvSource::new().with("ANODIZER_GITHUB_API_BASE", "https://override.test");
        assert_eq!(
            github_api_base_with_config(Some(&urls), &env),
            "https://github.example.com/api/v3"
        );
    }

    #[test]
    fn github_api_base_with_config_falls_back_to_env_resolver() {
        let env =
            crate::MapEnvSource::new().with("ANODIZER_GITHUB_API_BASE", "https://override.test/");
        assert_eq!(
            github_api_base_with_config(None, &env),
            "https://override.test"
        );
        let unset = crate::MapEnvSource::new();
        assert_eq!(
            github_api_base_with_config(None, &unset),
            "https://api.github.com"
        );
    }

    #[test]
    fn test_body_read_error_message_uses_descriptive_prefix() {
        // Check the exact wording: callers may parse / match on this string,
        // and the error-body contract requires the
        // `"could not read response body: "` prefix verbatim.
        let formatted = body_read_error_message("connection reset by peer");
        assert_eq!(
            formatted,
            "could not read response body: connection reset by peer"
        );
    }

    #[test]
    fn test_body_read_error_message_with_io_error() {
        let io_err = std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "stream ended early");
        let formatted = body_read_error_message(io_err);
        assert!(
            formatted.starts_with("could not read response body: "),
            "format must keep the descriptive prefix: {formatted}"
        );
        assert!(
            formatted.contains("stream ended early"),
            "format must include the underlying error: {formatted}"
        );
    }

    /// Every function that sends a whole file in one request sets the
    /// deadline [`UploadPolicy::deadline_for`] gives that file, and its
    /// publisher builds the client through the policy, so a client-wide
    /// request limit never cuts a large upload on a slow link.
    #[test]
    fn every_whole_file_upload_takes_its_deadline_from_the_upload_policy() {
        use crate::test_helpers::test_sources::production_corpus;

        // octocrab takes a hyper service, which the policy's reqwest
        // builders cannot build; the connector reads the policy's fields.
        const OWN_CLIENT: &[(&str, &[&str])] = &[(
            "crates/stage-release/src/github/client.rs",
            &[
                "UPLOAD_POLICY",
                "set_connect_timeout(Some(policy.connect))",
                "set_read_timeout(Some(policy.answer))",
                "set_write_timeout(Some(policy.idle))",
            ],
        )];
        const UPLOADS: usize = 9;

        let corpus = production_corpus();
        let relative = |path: &std::path::Path| {
            let text = path.to_string_lossy().replace('\\', "/");
            text[text.find("crates/").unwrap_or(0)..].to_string()
        };
        let mut uploads = Vec::new();
        let mut missing_deadline = Vec::new();
        let mut publisher_dirs = std::collections::BTreeSet::new();
        for source in corpus {
            for body in &source.bodies {
                let reads_a_file = ["fs::read(", "File::open(", "Part::file("]
                    .iter()
                    .any(|needle| body.contains(needle));
                if !(body.contains(".multipart(") || (body.contains(".body(") && reads_a_file)) {
                    continue;
                }
                let path = relative(&source.path);
                let name = body.lines().next().unwrap_or_default().trim().to_string();
                if !body.contains("deadline_for(") {
                    missing_deadline.push(format!("{path}: {name}"));
                }
                publisher_dirs.insert(path[..path.rfind('/').unwrap_or(0)].to_string());
                uploads.push(format!("{path}: {name}"));
            }
        }
        assert!(
            missing_deadline.is_empty(),
            "a whole-file upload sets `.timeout(UPLOAD_POLICY.deadline_for(len))`: {missing_deadline:#?}"
        );
        assert_eq!(uploads.len(), UPLOADS, "whole-file uploads: {uploads:#?}");

        let builds_through_policy: Vec<&String> = publisher_dirs
            .iter()
            .filter(|dir| {
                !corpus.iter().any(|source| {
                    let path = relative(&source.path);
                    path.starts_with(dir.as_str())
                        && (source.text.contains("blocking_builder(")
                            || source.text.contains("async_builder("))
                })
            })
            .collect();
        assert!(
            builds_through_policy.is_empty(),
            "an upload's client is built by `UPLOAD_POLICY.blocking_builder` or `async_builder`: {builds_through_policy:#?}"
        );

        for (file, needles) in OWN_CLIENT {
            let source = corpus
                .iter()
                .find(|source| relative(&source.path) == *file)
                .unwrap_or_else(|| panic!("{file} is a production source"));
            for needle in *needles {
                assert!(source.text.contains(needle), "{file} names `{needle}`");
            }
        }
    }
}
