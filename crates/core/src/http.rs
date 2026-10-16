//! HTTP client helpers shared by every stage that talks to a remote.
//!
//! All anodizer HTTP traffic should go through `blocking_client(...)` so that
//! the `User-Agent`, default-roots, and timeout policy stay consistent across
//! publishers, announcers, and the release backends. A client that sends whole
//! files is built by [`UPLOAD_POLICY`], and each upload request sets the
//! deadline [`TransferClient::deadline_for`] gives its file.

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
/// download goes through [`TransferClient::download`], whose body is held
/// to the same rate.
///
/// The client an upload goes through is built by
/// [`blocking_builder`](Self::blocking_builder) or
/// [`async_builder`](Self::async_builder): connect bounded by `connect`, TCP
/// keepalive probes after `idle` without traffic, and on Linux the
/// connection dropped when sent data stays unacknowledged for `idle`. A
/// request on that client without a deadline of its own, such as an API
/// call beside the upload, keeps the `request_limit` the builder is given,
/// and the client's [`deadline_for`](TransferClient::deadline_for) reads
/// that same limit.
///
/// ```no_run
/// use anodizer_core::http::{UPLOAD_POLICY, request_limit};
/// # fn f(path: &std::path::Path) -> anyhow::Result<()> {
/// let client = UPLOAD_POLICY.blocking_builder(request_limit::GEMFURY).build()?;
/// let body = std::fs::read(path)?;
/// client
///     .put("https://example.com/upload")
///     .timeout(client.deadline_for(body.len() as u64))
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

/// Declares each named request limit once: the const in [`request_limit`]
/// and its entry in [`REQUEST_LIMITS`] come from the same line.
macro_rules! request_limits {
    ($($(#[doc = $doc:literal])* $name:ident = $secs:literal;)*) => {
        /// The request limit of each client the upload policy builds, named
        /// by the publisher or stage that builds it. A client built from one
        /// of these by [`UploadPolicy::blocking_builder`] or
        /// [`UploadPolicy::async_builder`] keeps the limit for its API calls
        /// and gives its transfers deadlines that never fall below it. A
        /// client that sends only API documents takes one of these too, so
        /// a server that never answers ends its request.
        pub mod request_limit {
            use std::time::Duration;
            $(
                $(#[doc = $doc])*
                pub const $name: Duration = Duration::from_secs($secs);
            )*
        }

        /// Every [`request_limit`] by its name, so a check can compare the
        /// limits with the documentation that states them.
        pub const REQUEST_LIMITS: &[(&str, Duration)] =
            &[$((stringify!($name), request_limit::$name)),*];
    };
}

request_limits! {
    /// Artifactory and the generic HTTP `uploads` publisher.
    ARTIFACTORY = 300;
    /// The bucket requests of blob storage, held by object_store's client.
    BLOB = 300;
    /// The published `.crate` read when a crate version already exists.
    CARGO_PUBLISHED_CRATE = 30;
    /// Chocolatey.
    CHOCOLATEY = 300;
    /// Cloudsmith.
    CLOUDSMITH = 60;
    /// Gemfury.
    GEMFURY = 60;
    /// Gitea.
    GITEA = 300;
    /// GitHub's `/rate_limit` check, made before the release calls and
    /// when an asset upload is rate limited.
    GITHUB_RATE_LIMIT = 30;
    /// GitLab.
    GITLAB = 300;
    /// Iru.
    IRU = 60;
    /// The milestone list and close calls on GitHub, GitLab and Gitea.
    MILESTONES = 60;
    /// PyPI.
    PYPI = 60;
    /// The download behind [`sha256_url`](super::sha256_url).
    SHA256_URL = 300;
    /// The release assets `verify-release` reads back.
    VERIFY_RELEASE_ASSET = 120;
}

/// How long a dead peer goes unnoticed on a connection built by
/// [`UploadPolicy::blocking_builder`] or [`UploadPolicy::async_builder`],
/// by operating system.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdleLimit {
    /// The operating system, as the documentation names it.
    pub os: &'static str,
    /// The keepalive probes sent, `idle` apart, after `idle` without traffic,
    /// before the connection is dropped.
    pub probes: u32,
}

impl IdleLimit {
    /// The time from the last traffic to the dropped connection under
    /// `policy`: `idle`, then `probes` probes `idle` apart.
    pub fn after(&self, policy: &UploadPolicy) -> Duration {
        policy.idle.saturating_mul(1 + self.probes)
    }
}

/// The keepalive probe count each operating system runs with.
///
/// - Linux: one probe, after which `TCP_USER_TIMEOUT` (set to `idle`) drops
///   the connection, since the probe's data stays unacknowledged.
/// - macOS: 3 probes, reqwest's `tcp_keepalive_retries` default
///   (reqwest 0.13.5 `src/async_impl/client.rs`, `tcp_keepalive_retries:
///   Some(3)`).
/// - Windows: 10 probes, the system's fixed count; hyper-util applies the
///   retry count only on the Unix targets it lists (hyper-util 0.1.21
///   `src/client/legacy/connect/http.rs`, `ka_with_retries`).
pub const IDLE_LIMITS: &[IdleLimit] = &[
    IdleLimit {
        os: "Linux",
        probes: 1,
    },
    IdleLimit {
        os: "macOS",
        probes: 3,
    },
    IdleLimit {
        os: "Windows",
        probes: 10,
    },
];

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

    /// A blocking client builder whose client gets this policy's connection
    /// settings, and `request_limit` on every request that sets no deadline
    /// of its own, when it is [built](TransferBuilder::build).
    pub fn blocking_builder(
        &self,
        request_limit: Duration,
    ) -> TransferBuilder<reqwest::blocking::ClientBuilder> {
        TransferBuilder {
            builder: reqwest::blocking::Client::builder().user_agent(USER_AGENT),
            policy: *self,
            request_limit,
        }
    }

    /// The async counterpart of [`blocking_builder`](Self::blocking_builder).
    pub fn async_builder(
        &self,
        request_limit: Duration,
    ) -> TransferBuilder<reqwest::ClientBuilder> {
        TransferBuilder {
            builder: reqwest::Client::builder().user_agent(USER_AGENT),
            policy: *self,
            request_limit,
        }
    }
}

/// A client builder [`TransferBuilder::build`] can finish: the settings the
/// upload policy owns, and the build itself. Implemented for the blocking
/// and the async reqwest builder.
pub trait PolicySettings: Sized {
    /// The client the builder builds.
    type Client;
    /// The error a failed build returns.
    type Error;
    /// Set the limit on each request.
    fn timeout(self, limit: Duration) -> Self;
    /// Set the limit on opening a connection.
    fn connect_timeout(self, limit: Duration) -> Self;
    /// Set the idle time before the first keepalive probe.
    fn tcp_keepalive(self, idle: Duration) -> Self;
    /// Set the time between keepalive probes.
    fn tcp_keepalive_interval(self, idle: Duration) -> Self;
    /// Set the time sent data may stay unacknowledged, where the system has
    /// that socket option.
    fn tcp_user_timeout(self, idle: Duration) -> Self;
    /// Build the client.
    fn build(self) -> Result<Self::Client, Self::Error>;
}

macro_rules! policy_settings {
    ($builder:ty, $client:ty) => {
        impl PolicySettings for $builder {
            type Client = $client;
            type Error = reqwest::Error;
            fn build(self) -> reqwest::Result<$client> {
                <$builder>::build(self)
            }
            fn timeout(self, limit: Duration) -> Self {
                <$builder>::timeout(self, limit)
            }
            fn connect_timeout(self, limit: Duration) -> Self {
                <$builder>::connect_timeout(self, limit)
            }
            fn tcp_keepalive(self, idle: Duration) -> Self {
                <$builder>::tcp_keepalive(self, idle)
            }
            fn tcp_keepalive_interval(self, idle: Duration) -> Self {
                <$builder>::tcp_keepalive_interval(self, idle)
            }
            #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
            fn tcp_user_timeout(self, idle: Duration) -> Self {
                <$builder>::tcp_user_timeout(self, idle)
            }
            // Only the systems above have a socket option for unacknowledged
            // data; elsewhere keepalive alone notices a dead peer (`IDLE_LIMITS`).
            #[cfg(not(any(target_os = "android", target_os = "fuchsia", target_os = "linux")))]
            fn tcp_user_timeout(self, _idle: Duration) -> Self {
                self
            }
        }
    };
}

policy_settings!(reqwest::blocking::ClientBuilder, reqwest::blocking::Client);
policy_settings!(reqwest::ClientBuilder, reqwest::Client);

/// A reqwest client builder that remembers the policy and request limit it
/// was set up with, so the client it builds hands out deadlines for that
/// same limit.
#[derive(Debug)]
pub struct TransferBuilder<B> {
    builder: B,
    policy: UploadPolicy,
    request_limit: Duration,
}

impl<B> TransferBuilder<B> {
    /// Apply further settings (headers, TLS, redirects) to the reqwest
    /// builder. [`build`](TransferBuilder::build) applies the policy after
    /// these settings, so a `timeout`, `connect_timeout`, `tcp_keepalive`,
    /// `tcp_keepalive_interval` or (on Linux) `tcp_user_timeout` set here
    /// has no effect: the client takes the request limit given to
    /// [`UploadPolicy::blocking_builder`] or [`UploadPolicy::async_builder`]
    /// and the policy's own settings.
    ///
    /// ```no_run
    /// use anodizer_core::http::{UPLOAD_POLICY, request_limit};
    /// # fn f() -> anyhow::Result<()> {
    /// let client = UPLOAD_POLICY
    ///     .blocking_builder(request_limit::GEMFURY)
    ///     .configure(|b| b.redirect(reqwest::redirect::Policy::none()))
    ///     .build()?;
    /// # Ok(()) }
    /// ```
    pub fn configure(self, apply: impl FnOnce(B) -> B) -> Self {
        Self {
            builder: apply(self.builder),
            ..self
        }
    }
}

impl<B> TransferBuilder<B> {
    /// The reqwest builder with the policy's settings applied over whatever
    /// [`configure`](Self::configure) set.
    fn with_policy(self) -> B
    where
        B: PolicySettings,
    {
        let Self {
            builder,
            policy,
            request_limit,
        } = self;
        builder
            .timeout(request_limit)
            .connect_timeout(policy.connect)
            .tcp_keepalive(policy.idle)
            .tcp_keepalive_interval(policy.idle)
            .tcp_user_timeout(policy.idle)
    }
}

impl<B: PolicySettings> TransferBuilder<B> {
    /// Build the client, with the policy's settings applied over whatever
    /// [`configure`](Self::configure) set.
    pub fn build(self) -> Result<TransferClient<B::Client>, B::Error> {
        let (policy, request_limit) = (self.policy, self.request_limit);
        Ok(TransferClient {
            client: self.with_policy().build()?,
            policy,
            request_limit,
        })
    }
}

/// A client built by [`UploadPolicy::blocking_builder`] or
/// [`UploadPolicy::async_builder`]. It dereferences to the reqwest client,
/// and [`deadline_for`](Self::deadline_for) gives a transfer through it a
/// deadline based on the request limit the client was built with.
#[derive(Debug, Clone)]
pub struct TransferClient<C> {
    client: C,
    policy: UploadPolicy,
    request_limit: Duration,
}

impl<C> std::ops::Deref for TransferClient<C> {
    type Target = C;

    fn deref(&self) -> &C {
        &self.client
    }
}

impl<C> TransferClient<C> {
    /// The limit of a request through this client that sets no deadline of
    /// its own.
    pub fn request_limit(&self) -> Duration {
        self.request_limit
    }

    /// The deadline of a request moving `len` bytes through this client:
    /// [`UploadPolicy::deadline_for`] with the client's request limit.
    pub fn deadline_for(&self, len: u64) -> Duration {
        self.policy.deadline_for(len, self.request_limit)
    }
}

impl TransferClient<reqwest::blocking::Client> {
    /// Send `request`, built on this client, as a whole-file download.
    ///
    /// The answer's headers and each read of the body wait up to the
    /// client's request limit, so a body that stops moving ends there.
    /// [`Download::read_to`] ends a body that moves slower than the
    /// policy's `min_rate`. A failed send keeps only the origin of the URL,
    /// as [`redacted`] does.
    pub fn download(
        &self,
        request: reqwest::blocking::RequestBuilder,
    ) -> Result<Download, RequestError> {
        let started = Instant::now();
        Ok(Download {
            response: request.send().map_err(RequestError::new)?,
            started,
            request_limit: self.request_limit,
            policy: self.policy,
        })
    }
}

/// A whole-file download sent by [`TransferClient::download`].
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
    /// [`deadline_for(received, request_limit)`](UploadPolicy::deadline_for)
    /// for the bytes received so far. The deadline grows as bytes arrive, so
    /// a body of any size is read while it moves at the policy's
    /// `min_rate`, and a slower one ends; a `Content-Length` the answer
    /// declares does not extend it. The check runs after each read, and one
    /// read waits at most the client's request limit.
    pub fn read_to(mut self, sink: &mut dyn Write, cap: u64) -> std::io::Result<u64> {
        let limit = cap.saturating_add(1);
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
            let elapsed = self.started.elapsed();
            if elapsed > self.policy.deadline_for(received, self.request_limit) {
                return Err(too_slow_error(&self.policy, received, elapsed));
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

/// The error of a download that fell below `policy`'s rate.
fn too_slow_error(policy: &UploadPolicy, received: u64, elapsed: Duration) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        format!(
            "download slower than {} per second: {} in {elapsed:?}",
            crate::text::count_noun(policy.min_rate, "byte", "bytes"),
            crate::text::count_noun(received, "byte", "bytes"),
        ),
    )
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

/// A `reqwest::Error` as an [`anyhow::Error`], with the request URL cut to
/// its origin.
///
/// reqwest prints the URL with the error ("error sending request for url
/// (…)"), so a webhook URL or a bot token held in the path reaches every
/// message that prints it. The error keeps `scheme://host[:port]` and drops
/// the userinfo, path, query and fragment, so a mistyped API host still shows
/// in the message: `error sending request (https://gitea.example.com):
/// client error (Connect): dns error: …`. The causes below it are kept, so
/// `{:#}` still names why the request failed. Every production site that
/// wraps or prints a reqwest error goes through this, through
/// [`TransferClient::download`], or through
/// [`HttpError::new`](crate::retry::HttpError::new), which cut the URL the
/// same way.
pub fn redacted(e: reqwest::Error) -> anyhow::Error {
    anyhow::Error::new(RequestError::new(e))
}

/// A `reqwest::Error` whose URL is cut to its origin; see [`redacted`].
#[derive(Debug)]
pub struct RequestError {
    error: reqwest::Error,
    origin: Option<String>,
}

impl RequestError {
    /// Wrap `e`, keeping only the origin of its request URL.
    pub fn new(e: reqwest::Error) -> Self {
        let origin = e.url().map(url_origin);
        Self {
            error: e.without_url(),
            origin,
        }
    }
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.origin {
            Some(origin) => write!(f, "{} ({origin})", self.error),
            None => std::fmt::Display::fmt(&self.error, f),
        }
    }
}

impl std::error::Error for RequestError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        // The Display above printed the reqwest error itself, so the chain
        // goes on with its cause.
        std::error::Error::source(&self.error)
    }
}

/// `scheme://host[:port]` of `url`, the port only when it is not the
/// scheme's default.
fn url_origin(url: &reqwest::Url) -> String {
    let host = url.host_str().unwrap_or_default();
    match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    }
}

mod display;
pub use display::*;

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
        Err(err) => body_read_error_message(format_args!("{:#}", redacted(err))),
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
        Err(err) => body_read_error_message(format_args!("{:#}", redacted(err))),
    }
}

/// Download `url` (blocking) and return the lowercase-hex SHA-256 of its
/// body — the canonical "fetch a release artifact, hash it" helper for
/// publishers that must fill a digest they were not handed (e.g. the
/// homebrew-core formula bump when no `sha256:` override is configured).
///
/// The download goes through [`TransferClient::download`] on a client built
/// by [`UPLOAD_POLICY`], so a large release tarball on a
/// slow link is read while it moves at 32 KiB/s or faster. A non-2xx
/// response is a hard error carrying the status and body so the caller need
/// not re-classify.
pub fn sha256_url(url: &str) -> Result<String> {
    let client = UPLOAD_POLICY
        .blocking_builder(request_limit::SHA256_URL)
        .build()
        .context("build download client")?;
    sha256_url_with(&client, url)
}

/// [`sha256_url`] through `client`.
fn sha256_url_with(
    client: &TransferClient<reqwest::blocking::Client>,
    url: &str,
) -> Result<String> {
    use sha2::Digest as _;
    let download = client
        .download(client.get(url))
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
mod tests;
