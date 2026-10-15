//! HTTP client helpers shared by every stage that talks to a remote.
//!
//! All anodizer HTTP traffic should go through `blocking_client(...)` so that
//! the `User-Agent`, default-roots, and timeout policy stay consistent across
//! publishers, announcers, and the release backends. A client that sends whole
//! files is built by [`UPLOAD_POLICY`], and each upload request sets the
//! deadline [`UploadPolicy::deadline_for`] gives its file.

use std::io::{Read as _, Write};
use std::time::{Duration, Instant};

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
/// at `min_rate`, then `answer` for the server's reply, and never less than
/// the request limit of the client it goes through. A server that takes the
/// file and never answers ends the upload at that deadline. A whole-file
/// download goes through [`download`](Self::download), whose body is held
/// to the same rate.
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
/// const REQUEST_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);
/// let client = UPLOAD_POLICY.blocking_builder(REQUEST_LIMIT).build()?;
/// let body = std::fs::read(path)?;
/// client
///     .put("https://example.com/upload")
///     .timeout(UPLOAD_POLICY.deadline_for(body.len() as u64, REQUEST_LIMIT))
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
    /// The deadline of a request moving `len` bytes through a client whose
    /// requests are otherwise limited to `request_limit`: `connect`, plus
    /// `len` at `min_rate`, plus `answer`, or `request_limit` when that is
    /// longer, so a small file never gets less time than the client's other
    /// requests.
    pub fn deadline_for(&self, len: u64, request_limit: Duration) -> Duration {
        let sending_ms = (u128::from(len) * 1000).div_ceil(u128::from(self.min_rate.max(1)));
        let sending = Duration::from_millis(u64::try_from(sending_ms).unwrap_or(u64::MAX));
        self.connect
            .saturating_add(sending)
            .saturating_add(self.answer)
            .max(request_limit)
    }

    /// Send `request` as a whole-file download through a client built by
    /// [`blocking_builder`](Self::blocking_builder) with `request_limit`.
    ///
    /// With the body's length known beforehand (`expected_len`), the
    /// request takes `deadline_for(expected_len, request_limit)` as a
    /// whole. Without it, the answer's headers and each read of the body
    /// wait up to `request_limit`, and [`Download::read_to`] ends a body
    /// that moves slower than `min_rate`.
    pub fn download(
        &self,
        request: reqwest::blocking::RequestBuilder,
        request_limit: Duration,
        expected_len: Option<u64>,
    ) -> reqwest::Result<Download> {
        let started = Instant::now();
        let request = match expected_len {
            Some(len) => request.timeout(self.deadline_for(len, request_limit)),
            None => request,
        };
        Ok(Download {
            response: request.send()?,
            started,
            request_limit,
            policy: *self,
        })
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

/// A whole-file download sent by [`UploadPolicy::download`].
#[derive(Debug)]
pub struct Download {
    response: reqwest::blocking::Response,
    started: Instant,
    request_limit: Duration,
    policy: UploadPolicy,
}

impl Download {
    /// The answer's status.
    pub fn status(&self) -> reqwest::StatusCode {
        self.response.status()
    }

    /// The answer's headers.
    pub fn headers(&self) -> &reqwest::header::HeaderMap {
        self.response.headers()
    }

    /// The answer itself, for reading an error body.
    pub fn into_response(self) -> reqwest::blocking::Response {
        self.response
    }

    /// Copy the body into `sink`, reading at most `cap + 1` bytes, and
    /// return the count read: a count above `cap` means the body is longer
    /// than `cap`.
    ///
    /// The download fails with [`std::io::ErrorKind::TimedOut`] once it has
    /// run, from the request's start, longer than
    /// [`deadline_for(n, request_limit)`](UploadPolicy::deadline_for), where
    /// `n` is the larger of the bytes received and the `Content-Length`
    /// (when the answer gives one, counted up to `cap + 1`). The deadline
    /// grows as bytes arrive, so a body of any size is read while it moves
    /// at the policy's `min_rate`, and a slower one ends. The check runs
    /// after each read, and one read waits at most `deadline_for(0,
    /// request_limit)`.
    pub fn read_to(mut self, sink: &mut dyn Write, cap: u64) -> std::io::Result<u64> {
        let limit = cap.saturating_add(1);
        let announced = self.response.content_length().unwrap_or(0).min(limit);
        let mut buf = vec![0u8; 64 * 1024];
        let mut received = 0u64;
        while received < limit {
            let want = usize::try_from(limit - received).map_or(buf.len(), |n| n.min(buf.len()));
            let n = self.response.read(&mut buf[..want])?;
            if n == 0 {
                break;
            }
            received += n as u64;
            sink.write_all(&buf[..n])?;
            let deadline = self
                .policy
                .deadline_for(received.max(announced), self.request_limit);
            if self.started.elapsed() > deadline {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "download slower than {} bytes per second: {received} bytes in {:?}",
                        self.policy.min_rate,
                        self.started.elapsed()
                    ),
                ));
            }
        }
        Ok(received)
    }

    /// The whole body, read as [`read_to`](Self::read_to) reads it.
    pub fn bytes(self) -> std::io::Result<Vec<u8>> {
        let mut body = Vec::new();
        self.read_to(&mut body, u64::MAX)?;
        Ok(body)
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

/// The limit of the API calls on the client [`sha256_url`] downloads
/// through, and the least time its download is given.
const SHA256_URL_REQUEST_LIMIT: Duration = Duration::from_secs(300);

/// Download `url` (blocking) and return the lowercase-hex SHA-256 of its
/// body — the canonical "fetch a release artifact, hash it" helper for
/// publishers that must fill a digest they were not handed (e.g. the
/// homebrew-core formula bump when no `sha256:` override is configured).
///
/// The download goes through [`UPLOAD_POLICY`]'s
/// [`download`](UploadPolicy::download), so a large release tarball on a
/// slow link is read while it moves at 32 KiB/s or faster. A non-2xx
/// response is a hard error carrying the status and body so the caller need
/// not re-classify.
pub fn sha256_url(url: &str) -> Result<String> {
    let client = UPLOAD_POLICY
        .blocking_builder(SHA256_URL_REQUEST_LIMIT)
        .build()
        .context("build download client")?;
    sha256_url_with(&client, url)
}

/// [`sha256_url`] through `client`.
fn sha256_url_with(client: &reqwest::blocking::Client, url: &str) -> Result<String> {
    use sha2::Digest as _;
    let download = UPLOAD_POLICY
        .download(client.get(url), SHA256_URL_REQUEST_LIMIT, None)
        .with_context(|| format!("download {url}"))?;
    let status = download.status();
    if !status.is_success() {
        anyhow::bail!(
            "download {} returned HTTP {}: {}",
            url,
            status,
            body_of_blocking(download.into_response())
        );
    }
    let mut hasher = HashWriter(sha2::Sha256::new());
    download
        .read_to(&mut hasher, u64::MAX)
        .with_context(|| format!("read download body from {url}"))?;
    Ok(crate::hashing::hex_lower(&hasher.0.finalize()))
}

/// A [`Write`] that feeds a SHA-256 hasher.
struct HashWriter(sha2::Sha256);

impl Write for HashWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        sha2::Digest::update(&mut self.0, buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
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
        assert_eq!(
            UPLOAD_POLICY.deadline_for(0, Duration::ZERO),
            Duration::from_secs(150)
        );
        assert_eq!(
            UPLOAD_POLICY.deadline_for(32 * 1024 * 1024, Duration::from_secs(300)),
            Duration::from_secs(150 + 1024)
        );
        assert_eq!(
            UPLOAD_POLICY.deadline_for(1, Duration::ZERO),
            Duration::from_millis(150_001),
            "a part of a millisecond is rounded up"
        );
        assert_eq!(
            UploadPolicy {
                min_rate: 1,
                ..UPLOAD_POLICY
            }
            .deadline_for(u64::MAX, Duration::ZERO),
            Duration::from_millis(u64::MAX) + Duration::from_secs(150),
            "a sending time past u64 milliseconds stops there instead of overflowing"
        );
    }

    #[test]
    fn a_small_upload_keeps_the_clients_request_limit() {
        assert_eq!(
            UPLOAD_POLICY.deadline_for(1024 * 1024, Duration::from_secs(300)),
            Duration::from_secs(300),
            "1 MiB needs 32 s at the rate floor, so the 300 s limit is longer"
        );
        assert_eq!(
            UPLOAD_POLICY.deadline_for(1024 * 1024, Duration::from_secs(60)),
            Duration::from_secs(150 + 32)
        );
        assert_eq!(
            UPLOAD_POLICY.deadline_for(1, Duration::from_secs(300)),
            Duration::from_secs(300)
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
        .deadline_for(body.len() as u64, Duration::ZERO);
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
            .timeout(SHORT.deadline_for(64 * 1024, Duration::ZERO))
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

    /// The URL of a file whose body trickles, as
    /// [`spawn_trickling_http_responder`](crate::test_helpers::responder::spawn_trickling_http_responder)
    /// sends it.
    fn trickling(head: &'static str, chunk: usize, chunks: usize, gap: Duration) -> String {
        let addr = crate::test_helpers::responder::spawn_trickling_http_responder(
            head, chunk, chunks, gap,
        );
        format!("http://{addr}/file")
    }

    /// A policy whose rate floor a test can fall below.
    const SLOW_FLOOR: UploadPolicy = UploadPolicy {
        connect: Duration::from_millis(100),
        idle: Duration::from_secs(1),
        answer: Duration::from_millis(300),
        min_rate: 10 * 1024,
    };

    #[test]
    fn a_download_outlasts_the_clients_request_limit() {
        let url = trickling(
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n",
            1,
            5,
            Duration::from_millis(90),
        );
        let client = UPLOAD_POLICY
            .blocking_builder(Duration::from_millis(200))
            .build()
            .unwrap();
        let digest = sha256_url_with(&client, &url)
            .expect("the body is read while it moves, past the request limit");
        assert_eq!(
            digest,
            "dcaee57a8101f9b948dd74b43f69c82b8c4d2382abee8e60b997a362e888c576"
        );
    }

    #[test]
    fn a_download_longer_than_its_request_limit_is_read_while_it_moves() {
        let url = trickling(
            "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n",
            1024,
            50,
            Duration::from_millis(20),
        );
        let client = SLOW_FLOOR
            .blocking_builder(Duration::from_millis(200))
            .build()
            .unwrap();
        let started = Instant::now();
        let body = SLOW_FLOOR
            .download(client.get(&url), Duration::from_millis(200), None)
            .unwrap()
            .bytes()
            .expect("50 KiB/s is above the 10 KiB/s floor");
        assert_eq!(body.len(), 50 * 1024);
        assert!(started.elapsed() > Duration::from_millis(400));
    }

    #[test]
    fn a_download_slower_than_the_rate_floor_ends() {
        let url = trickling(
            "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n",
            256,
            200,
            Duration::from_millis(50),
        );
        let client = SLOW_FLOOR
            .blocking_builder(Duration::from_millis(200))
            .build()
            .unwrap();
        let started = Instant::now();
        let err = SLOW_FLOOR
            .download(client.get(&url), Duration::from_millis(200), None)
            .unwrap()
            .bytes()
            .expect_err("5 KiB/s is below the 10 KiB/s floor");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_download_is_read_up_to_one_byte_past_its_cap() {
        let url = trickling(
            "HTTP/1.1 200 OK\r\nContent-Length: 4096\r\n\r\n",
            4096,
            1,
            Duration::ZERO,
        );
        let client = SLOW_FLOOR
            .blocking_builder(Duration::from_secs(5))
            .build()
            .unwrap();
        let mut sink = Vec::new();
        let read = SLOW_FLOOR
            .download(client.get(&url), Duration::from_secs(5), None)
            .unwrap()
            .read_to(&mut sink, 100)
            .unwrap();
        assert_eq!((read, sink.len()), (101, 101));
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

    /// A production source's path from `crates/`, written with `/`.
    fn relative(path: &std::path::Path) -> String {
        let text = path.to_string_lossy().replace('\\', "/");
        text[text.find("crates/").unwrap_or(0)..].to_string()
    }

    /// The name of the function a body opens with.
    fn fn_name(body: &str) -> String {
        let head = &body[body.find("fn ").map_or(0, |at| at + 3)..];
        head.chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect()
    }

    /// What a structural scan makes of one function body.
    #[derive(Debug, PartialEq, Eq)]
    enum Transfer {
        /// Moves no request or response body.
        Unrelated,
        /// A whole-file transfer bounded by the upload policy.
        Bounded,
        /// Listed with the reason it needs no policy.
        Listed,
        /// Moves a body with no bound from the policy.
        Unbounded,
    }

    /// Request bodies that are API payloads a server answers at once:
    /// small JSON, form or text documents built in memory.
    const API_SENDERS: &[(&str, &str, &str)] = &[
        (
            "crates/stage-announce/src/bluesky.rs",
            "send_bluesky",
            "a login and a post JSON document",
        ),
        (
            "crates/stage-announce/src/discourse.rs",
            "send_discourse",
            "a topic JSON document",
        ),
        (
            "crates/stage-announce/src/email.rs",
            "send_smtp",
            "an e-mail message built in memory, not an HTTP request",
        ),
        (
            "crates/stage-announce/src/http.rs",
            "post_json",
            "an announcement JSON document",
        ),
        (
            "crates/stage-announce/src/linkedin.rs",
            "send_linkedin_to",
            "a share JSON document",
        ),
        (
            "crates/stage-announce/src/opencollective.rs",
            "do_mutation",
            "a GraphQL JSON document",
        ),
        (
            "crates/stage-announce/src/telegram.rs",
            "send_telegram",
            "a message JSON document",
        ),
        (
            "crates/stage-announce/src/twitter.rs",
            "send_twitter",
            "a tweet JSON document",
        ),
        (
            "crates/stage-announce/src/webhook.rs",
            "send_webhook",
            "a webhook message",
        ),
        (
            "crates/stage-publish/src/actions_oidc.rs",
            "post_mint_token",
            "a token-exchange JSON document",
        ),
        (
            "crates/stage-publish/src/krew/flow.rs",
            "submit_krew_release_webhook",
            "a release-request JSON document",
        ),
        (
            "crates/stage-publish/src/mcp/auth.rs",
            "get_token",
            "a login JSON document, one per provider",
        ),
        (
            "crates/stage-publish/src/mcp/mod.rs",
            "publish_payload",
            "a server.json document",
        ),
        (
            "crates/stage-publish/src/mcp/publisher.rs",
            "rollback_one_target",
            "a status JSON document",
        ),
    ];

    /// object_store sends a file in parts through its own client, whose
    /// request limit is the policy's deadline for the parts in flight.
    const UPLOAD_PER_PART: &[(&str, &str)] = &[(
        "crates/stage-blob/src/store.rs",
        "object_store_request_limit",
    )];

    /// object_store reads an object a part at a time under that same limit.
    const DOWNLOAD_PER_PART: &[(&str, &str)] =
        &[("crates/stage-blob/src/upload.rs", "object_matches_reader")];

    /// Answers read as raw bytes that are API documents.
    const API_READERS: &[(&str, &str, &str)] = &[(
        "crates/stage-verify-release/src/registry.rs",
        "manifest_digest_with",
        "an OCI manifest, a JSON document",
    )];

    fn listed(entries: &[(&str, &str, &str)], path: &str, name: &str) -> bool {
        entries
            .iter()
            .any(|(file, fn_name, _)| *file == path && *fn_name == name)
    }

    /// A function that sends a request body (`.body(`, `.multipart(`,
    /// `wrap_stream(`, `Body::from(`, `Body::wrap(`) sets the deadline
    /// [`UploadPolicy::deadline_for`] gives it, or is listed as sending an
    /// API payload. Where the body came from does not matter, so a sender
    /// handed its bytes or stream by a caller is held too.
    fn upload_transfer(path: &str, body: &str) -> Transfer {
        let name = fn_name(body);
        if UPLOAD_PER_PART.contains(&(path, name.as_str()))
            && body.contains("deadline_for(")
            && body.contains("UPLOAD_PART_BYTES")
        {
            return Transfer::Bounded;
        }
        let sends = [
            ".body(",
            ".multipart(",
            "wrap_stream(",
            "Body::from(",
            "Body::wrap(",
        ]
        .iter()
        .any(|needle| body.contains(needle));
        if !sends {
            Transfer::Unrelated
        } else if listed(API_SENDERS, path, &name) {
            Transfer::Listed
        } else if body.contains("deadline_for(") {
            Transfer::Bounded
        } else {
            Transfer::Unbounded
        }
    }

    /// A function that reads an HTTP answer's body as raw bytes
    /// (`.bytes()`, `io::copy(`, `.read(&mut`, `copy_to(`, `read_to_end(`
    /// beside a send or a ranged object read, or a call of the byte-reading
    /// retry helper, which sends and reads in one call) reads it through
    /// [`UploadPolicy::download`], or is listed as reading an API document.
    fn download_transfer(path: &str, body: &str) -> Transfer {
        const HELPER: &str = "retry_http_blocking_bytes";
        let name = fn_name(body);
        if DOWNLOAD_PER_PART.contains(&(path, name.as_str()))
            || (body.contains("UPLOAD_POLICY") && body.contains(".download("))
        {
            return Transfer::Bounded;
        }
        let reads = [
            ".bytes()",
            "io::copy(",
            ".read(&mut",
            "copy_to(",
            "read_to_end(",
        ]
        .iter()
        .any(|needle| body.contains(needle));
        let answers = [".send()", "send(attempt)", "get_opts("]
            .iter()
            .any(|needle| body.contains(needle));
        let helper = body.contains(HELPER)
            && !(path == "crates/core/src/retry/http.rs" && name.starts_with(HELPER));
        if !((reads && answers) || helper) {
            Transfer::Unrelated
        } else if listed(API_READERS, path, &name) {
            Transfer::Listed
        } else {
            Transfer::Unbounded
        }
    }

    /// Run `classify` over every production function body: no body is
    /// unbounded, every listed entry still names a body, and the bounded
    /// population is `population`.
    fn hold_transfers(
        classify: fn(&str, &str) -> Transfer,
        listed_entries: &[(&str, &str, &str)],
        population: usize,
        fix: &str,
    ) -> Vec<String> {
        use crate::test_helpers::test_sources::production_corpus;
        let mut bounded = Vec::new();
        let mut unbounded = Vec::new();
        let mut listed_found = Vec::new();
        for source in production_corpus() {
            let path = relative(&source.path);
            for body in &source.bodies {
                let found = format!("{path}: {}", fn_name(body));
                match classify(&path, body) {
                    Transfer::Unrelated => {}
                    Transfer::Bounded => bounded.push(found),
                    Transfer::Listed => listed_found.push((path.clone(), fn_name(body))),
                    Transfer::Unbounded => unbounded.push(found),
                }
            }
        }
        assert!(unbounded.is_empty(), "{fix}: {unbounded:#?}");
        for (file, name, _) in listed_entries {
            assert!(
                listed_found.iter().any(|(p, n)| p == file && n == name),
                "{file}: {name} names a function body that still matches"
            );
        }
        assert_eq!(bounded.len(), population, "{bounded:#?}");
        bounded
    }

    #[test]
    fn every_whole_file_upload_takes_its_deadline_from_the_upload_policy() {
        use crate::test_helpers::test_sources::production_corpus;

        // octocrab takes a hyper service, which the policy's reqwest
        // builders cannot build; the connector reads the policy's fields
        // and restarts its read limit on every write.
        const OWN_CLIENT: &[(&str, &[&str])] = &[(
            "crates/stage-release/src/github/client.rs",
            &[
                "UPLOAD_POLICY",
                "set_connect_timeout(Some(policy.connect))",
                "set_read_timeout(Some(policy.answer))",
                "set_write_timeout(Some(policy.idle))",
                "set_reset_reader_on_write(true)",
            ],
        )];

        let uploads = hold_transfers(
            upload_transfer,
            API_SENDERS,
            10,
            "a request that sends a body sets `.timeout(UPLOAD_POLICY.deadline_for(len, request_limit))`, \
             or is listed in API_SENDERS with its reason",
        );

        let corpus = production_corpus();
        // A per-part sender's client is object_store's, set up from the
        // policy where its limit is computed.
        let publisher_dirs: std::collections::BTreeSet<&str> = uploads
            .iter()
            .filter(|found| {
                !UPLOAD_PER_PART
                    .iter()
                    .any(|(file, name)| **found == format!("{file}: {name}"))
            })
            .map(|found| &found[..found.rfind('/').unwrap_or(0)])
            .collect();
        let without_policy_builder: Vec<&&str> = publisher_dirs
            .iter()
            .filter(|dir| {
                !corpus.iter().any(|source| {
                    relative(&source.path).starts_with(**dir)
                        && (source.text.contains("blocking_builder(")
                            || source.text.contains("async_builder("))
                })
            })
            .collect();
        assert!(
            without_policy_builder.is_empty(),
            "an upload's client is built by `UPLOAD_POLICY.blocking_builder` or `async_builder`: {without_policy_builder:#?}"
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

    #[test]
    fn every_whole_file_download_takes_its_deadline_from_the_upload_policy() {
        hold_transfers(
            download_transfer,
            API_READERS,
            4,
            "a whole-file download goes through `UPLOAD_POLICY.download`, or is listed in \
             API_READERS with its reason",
        );
    }

    #[test]
    fn the_transfer_scans_report_an_unbounded_body_in_every_spelling() {
        let path = "crates/x/src/lib.rs";
        for body in [
            "fn send(client: &Client, url: &str, data: Vec<u8>) {\n    client.put(url).body(data).send();\n}",
            "fn send(client: &Client, url: &str, stream: S) {\n    client.put(url).body(reqwest::Body::wrap_stream(stream)).send();\n}",
            "fn send(client: &Client, url: &str, file: File) {\n    client.put(url).body(Body::from(file)).send();\n}",
            "fn send(client: &Client, url: &str, form: Form) {\n    client.post(url).multipart(form).send();\n}",
        ] {
            assert_eq!(upload_transfer(path, body), Transfer::Unbounded, "{body}");
            let bounded = body.replace(
                ".send()",
                ".timeout(UPLOAD_POLICY.deadline_for(len, LIMIT)).send()",
            );
            assert_eq!(
                upload_transfer(path, &bounded),
                Transfer::Bounded,
                "{bounded}"
            );
        }
        assert_eq!(
            upload_transfer(
                "crates/stage-announce/src/webhook.rs",
                "fn send_webhook() {\n    client.post(u).body(m).send();\n}"
            ),
            Transfer::Listed
        );
        assert_eq!(
            upload_transfer(path, "fn get() {\n    client.get(u).send();\n}"),
            Transfer::Unrelated
        );

        for body in [
            "fn fetch() {\n    let resp = client.get(u).send()?;\n    resp.bytes()\n}",
            "fn fetch() {\n    let mut resp = client.get(u).send()?;\n    std::io::copy(&mut resp, &mut out)\n}",
            "fn fetch() {\n    let mut resp = client.get(u).send()?;\n    resp.read(&mut buf)\n}",
            "fn fetch() {\n    retry_http_blocking_bytes_deadline(log, p, d, c, |_| client.get(u).send(), m)\n}",
            "fn fetch() {\n    store.get_opts(&p, o).await?.bytes().await\n}",
        ] {
            assert_eq!(download_transfer(path, body), Transfer::Unbounded, "{body}");
        }
        assert_eq!(
            download_transfer(
                path,
                "fn fetch() {\n    UPLOAD_POLICY.download(client.get(u), LIMIT, None)?.bytes()\n}"
            ),
            Transfer::Bounded
        );
        assert_eq!(
            download_transfer(
                "crates/stage-verify-release/src/registry.rs",
                "fn manifest_digest_with() {\n    retry_http_blocking_bytes_deadline(l, p, d, c, s, m)\n}"
            ),
            Transfer::Listed
        );
        assert_eq!(
            download_transfer(
                path,
                "fn count() {\n    name.bytes().all(|b| b.is_ascii_digit())\n}"
            ),
            Transfer::Unrelated
        );
    }

    /// Every page of a publisher that uploads whole files states the
    /// policy's limits through the shared `transfer_limits` shortcode, and
    /// the shortcode carries the policy's numbers.
    #[test]
    fn every_upload_page_states_the_policys_time_limits() {
        use crate::test_helpers::docs_pages::{read_docs_page, repo_root};

        let shortcode = std::fs::read_to_string(
            repo_root().join("docs/site/templates/shortcodes/transfer_limits.md"),
        )
        .expect("the transfer_limits shortcode");
        let policy = UPLOAD_POLICY;
        let mib200 = policy
            .deadline_for(200 * 1024 * 1024, Duration::ZERO)
            .as_secs();
        let rounded = (mib200 + 300) / 600 * 10;
        for needle in [
            format!("{} seconds to connect", policy.connect.as_secs()),
            format!("{} KiB per second", policy.min_rate / 1024),
            format!(
                "{} minutes for the server to answer",
                policy.answer.as_secs() / 60
            ),
            format!("unacknowledged for {} minutes", policy.idle.as_secs() / 60),
            format!(
                "200 MiB file is given about {} hour {} minutes",
                rounded / 60,
                rounded % 60
            ),
        ] {
            assert!(
                shortcode.contains(&needle),
                "transfer_limits.md says `{needle}`"
            );
        }

        // Each page with the API call limit of its publisher's client.
        const PAGES: &[(&str, u64)] = &[
            ("publish/artifactory.md", 300),
            ("publish/chocolatey.md", 300),
            ("publish/cloudsmith.md", 60),
            ("publish/gemfury.md", 60),
            ("publish/iru.md", 60),
            ("publish/pypi.md", 60),
            ("publish/scm/gitea.md", 300),
            ("publish/scm/gitlab.md", 300),
            ("publish/upload.md", 300),
        ];
        for (page, api) in PAGES {
            let text = read_docs_page(page);
            let call = format!("{{{{ transfer_limits(api=\"{api} seconds\"");
            assert_eq!(text.matches(&call).count(), 1, "{page} calls `{call}` once");
        }

        let github = read_docs_page("publish/github.md");
        for needle in [
            format!("{} seconds to connect", policy.connect.as_secs()),
            format!("no progress for {} minutes", policy.idle.as_secs() / 60),
            format!("{} minutes to answer", policy.answer.as_secs() / 60),
            "starts again with every write".to_string(),
        ] {
            assert!(github.contains(&needle), "github.md says `{needle}`");
        }

        // object_store's request limit covers the 4 parts of 10 MiB a file
        // keeps in flight.
        let per_part = policy
            .deadline_for(4 * 10 * 1024 * 1024, Duration::from_secs(300))
            .as_secs();
        let blob = read_docs_page("publish/blob-storage.md");
        let needle = format!("{} minutes {} seconds", per_part / 60, per_part % 60);
        assert!(blob.contains(&needle), "blob-storage.md says `{needle}`");
    }
}
