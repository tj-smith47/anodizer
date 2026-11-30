use std::sync::Arc;

use anodizer_core::config::GitHubUrlsConfig;
use anyhow::{Context as _, Result};
use http::header::HeaderValue;
use octocrab::service::middleware::auth_header::AuthHeaderLayer;
use octocrab::service::middleware::base_uri::BaseUriLayer;
use octocrab::service::middleware::extra_headers::ExtraHeadersLayer;

use super::secondary_rate_limit::{RetryAfterCapture, RetryAfterLayer};
use crate::release_log;

/// Build an octocrab client, optionally configured for GitHub Enterprise.
///
/// Returns the client together with a [`RetryAfterCapture`] whose tower
/// middleware layer intercepts every HTTP response and stores the server's
/// `Retry-After` header value (integer seconds) so the retry loops can
/// honour it instead of always falling back to a constant.
///
/// When `github_urls` is `None` or has no custom API URL, this produces a
/// standard GitHub.com client.  When an `api` URL is set, the octocrab
/// builder's `base_uri` is pointed at the Enterprise API endpoint.  If
/// `upload` is set, `upload_uri` is also overridden (octocrab uses this for
/// release asset uploads).
///
/// Both the normal and `skip_tls_verify` paths use the manual
/// `OctocrabBuilder::with_service` / `with_layer` construction so the
/// `RetryAfterLayer` can be injected into the middleware stack before
/// octocrab's error mapping discards response headers.
pub(crate) fn build_octocrab_client(
    token: &str,
    github_urls: &Option<GitHubUrlsConfig>,
) -> Result<(octocrab::Octocrab, RetryAfterCapture)> {
    // The non-`skip_tls` branch builds its `hyper_rustls` connector without an
    // explicit provider, so it resolves the process-default rustls
    // `CryptoProvider`. The dependency graph links both `ring` and `aws-lc-rs`
    // (object_store/reqwest pull the latter under rustls 0.23), so rustls
    // refuses to auto-select and panics unless a default is installed. `main()`
    // installs `ring` at startup, but this constructor must not depend on a
    // particular binary entry point having run — unit tests build it directly
    // under nextest's process-per-test model. Install up front; idempotent.
    anodizer_core::tls::install_default_crypto_provider();

    let skip_tls = github_urls
        .as_ref()
        .and_then(|u| u.skip_tls_verify)
        .unwrap_or(false);

    let capture = RetryAfterCapture::new();

    let base_uri: http::Uri = if let Some(api) = github_urls.as_ref().and_then(|u| u.api.as_ref()) {
        api.parse()
            .context("release: invalid github_urls.api URL")?
    } else {
        // The one resolver, so the `ANODIZER_GITHUB_API_BASE` hook a run
        // reads for every other GitHub call reaches this client too.
        anodizer_core::github_host::api_base(github_urls.as_ref(), &anodizer_core::ProcessEnvSource)
            .parse()
            .context("release: invalid ANODIZER_GITHUB_API_BASE URL")?
    };

    let upload_uri: http::Uri = anodizer_core::github_host::upload_base(
        github_urls.as_ref(),
        &anodizer_core::ProcessEnvSource,
    )
    .parse()
    .context("release: invalid github_urls.upload URL")?;

    let auth_header: HeaderValue = format!("Bearer {}", token)
        .parse()
        .context("release: format auth header")?;

    let retry_layer = RetryAfterLayer::new(capture.clone());
    let headers_layer = ExtraHeadersLayer::new(Arc::new(vec![(
        http::header::USER_AGENT,
        HeaderValue::from_static("octocrab"),
    )]));
    let base_layer = BaseUriLayer::new(base_uri.clone());
    let auth_layer = AuthHeaderLayer::new(Some(auth_header), base_uri, upload_uri);

    // Layer order (innermost → outermost):
    //   hyper client → RetryAfter → ExtraHeaders → BaseUri → AuthHeader
    //
    // RetryAfterLayer sits closest to the transport so it sees the raw HTTP
    // response (with all headers) before any upper layer processes or
    // transforms it. octocrab's error mapping runs after all layers, so by
    // the time it strips headers the capture has already stored the value.
    //
    // The service chain is built inline because its body type
    // (`octocrab::body::OctoBody`) cannot be named outside octocrab; type
    // inference resolves it here.

    let connector = if skip_tls {
        release_log()
            .warn("TLS certificate verification disabled for GitHub API — this is insecure");

        let crypto_provider = rustls::crypto::ring::default_provider();
        let tls_config = rustls::ClientConfig::builder_with_provider(Arc::new(crypto_provider))
            .with_safe_default_protocol_versions()
            .context("release: configure TLS protocol versions")?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(DangerousNoCertVerifier::new()))
            .with_no_client_auth();

        hyper_rustls::HttpsConnectorBuilder::new()
            .with_tls_config(tls_config)
            .https_or_http()
            .enable_http1()
            .build()
    } else {
        hyper_rustls::HttpsConnectorBuilder::new()
            .with_native_roots()
            .context("release: load native TLS root certificates")?
            .https_or_http()
            .enable_http1()
            .build()
    };

    let connector = upload_connector(connector, &anodizer_core::http::UPLOAD_POLICY);

    let client = hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
        .build(connector);

    let octo = octocrab::OctocrabBuilder::new_empty()
        .with_service(client)
        .with_layer(&retry_layer)
        .with_layer(&headers_layer)
        .with_layer(&base_layer)
        .with_layer(&auth_layer)
        .with_auth(octocrab::AuthState::None)
        .build()
        .map_err(|e| match e {})?;

    Ok((octo, capture))
}

/// `inner` with each connection bounded by `policy`, handing the socket at
/// most [`MAX_WRITE`] bytes per write.
fn upload_connector<C>(
    inner: C,
    policy: &anodizer_core::http::UploadPolicy,
) -> CappedWrites<hyper_timeout::TimeoutConnector<C>>
where
    C: tower::Service<http::Uri> + Send,
    C::Response: hyper::rt::Read
        + hyper::rt::Write
        + hyper_util::client::legacy::connect::Connection
        + Send
        + Unpin,
    C::Future: Send + 'static,
    C::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let mut timeout = hyper_timeout::TimeoutConnector::new(inner);
    apply_upload_policy(&mut timeout, policy);
    CappedWrites(timeout)
}

/// The most bytes one write hands the socket.
///
/// Windows takes the whole of one large send into the kernel at once (a
/// 64 MiB send to a reader that reads nothing completed at once on
/// Windows Server), so a plain-HTTP upload whose body hyper writes in one
/// call finished writing at once, and the read limit then ran out while
/// the bytes were still moving. Writes of this size are taken only as the
/// peer reads, so each one restarts the read limit.
const MAX_WRITE: usize = 64 * 1024;

/// A connector whose connections write at most [`MAX_WRITE`] bytes per call.
#[derive(Clone)]
struct CappedWrites<C>(C);

impl<C> tower::Service<http::Uri> for CappedWrites<C>
where
    C: tower::Service<http::Uri>,
    C::Future: Send + 'static,
{
    type Response = CappedIo<C::Response>;
    type Error = C::Error;
    type Future = std::pin::Pin<
        Box<
            dyn std::future::Future<Output = std::result::Result<Self::Response, Self::Error>>
                + Send,
        >,
    >;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::result::Result<(), Self::Error>> {
        self.0.poll_ready(cx)
    }

    fn call(&mut self, uri: http::Uri) -> Self::Future {
        let connecting = self.0.call(uri);
        Box::pin(async move { connecting.await.map(CappedIo) })
    }
}

/// A connection writing at most [`MAX_WRITE`] bytes per call.
struct CappedIo<T>(T);

impl<T: hyper::rt::Read + Unpin> hyper::rt::Read for CappedIo<T> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: hyper::rt::ReadBufCursor<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl<T: hyper::rt::Write + Unpin> hyper::rt::Write for CappedIo<T> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let n = buf.len().min(MAX_WRITE);
        std::pin::Pin::new(&mut self.0).poll_write(cx, &buf[..n])
    }

    fn poll_write_vectored(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> std::task::Poll<std::io::Result<usize>> {
        // The leading slices that fit hand over unchanged, so no list is
        // built per call; a first slice longer than the cap goes as a
        // capped plain write. Leading empty slices are passed over first:
        // counted as fitting, they would hand the connection only empty
        // slices, and its `Ok(0)` reads to hyper as a connection that
        // wrote nothing.
        let start = bufs.iter().take_while(|buf| buf.is_empty()).count();
        let bufs = &bufs[start..];
        if bufs.is_empty() {
            return std::task::Poll::Ready(Ok(0));
        }
        let mut total = 0;
        let fit = bufs
            .iter()
            .take_while(|buf| {
                total += buf.len();
                total <= MAX_WRITE
            })
            .count();
        if fit == 0 {
            return self.poll_write(cx, &bufs[0]);
        }
        std::pin::Pin::new(&mut self.0).poll_write_vectored(cx, &bufs[..fit])
    }

    fn is_write_vectored(&self) -> bool {
        self.0.is_write_vectored()
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

impl<T: hyper_util::client::legacy::connect::Connection>
    hyper_util::client::legacy::connect::Connection for CappedIo<T>
{
    fn connected(&self) -> hyper_util::client::legacy::connect::Connected {
        self.0.connected()
    }
}

/// Bound each connection of the GitHub client by `policy`.
///
/// octocrab takes a hyper service, so the reqwest builders of the upload
/// policy cannot build this client; hyper-timeout bounds each read and
/// write on its own instead. A write that makes no progress for `idle`
/// fails. hyper keeps a read for the answer pending while it writes the
/// request body, and the read limit (`answer`) restarts on every write, so
/// a release asset of any size uploads while its bytes keep moving, and
/// the server is given `answer` to reply once the last byte is written.
fn apply_upload_policy<T>(
    timeout: &mut hyper_timeout::TimeoutConnector<T>,
    policy: &anodizer_core::http::UploadPolicy,
) {
    timeout.set_connect_timeout(Some(policy.connect));
    timeout.set_read_timeout(Some(policy.answer));
    timeout.set_write_timeout(Some(policy.idle));
    timeout.set_reset_reader_on_write(true);
}

/// A [`rustls::client::danger::ServerCertVerifier`] that accepts all certificates
/// unconditionally.  Used only when `github_urls.skip_tls_verify` is explicitly
/// enabled — typically for self-signed GitHub Enterprise instances in development
/// or air-gapped environments.
#[derive(Debug)]
struct DangerousNoCertVerifier {
    schemes: Vec<rustls::SignatureScheme>,
}

impl DangerousNoCertVerifier {
    fn new() -> Self {
        Self {
            schemes: rustls::crypto::ring::default_provider()
                .signature_verification_algorithms
                .supported_schemes(),
        }
    }
}

impl rustls::client::danger::ServerCertVerifier for DangerousNoCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.schemes.clone()
    }
}

/// Send a `DELETE` and read its status.
///
/// octocrab's typed `delete` helpers (`releases().delete`,
/// `release_assets().delete`) return `Ok(())` whatever status the server
/// answered, so a 403 on a release or asset delete read as success and the
/// caller carried on as if the object were gone. This maps the raw response
/// through the GitHub error path, so a non-2xx is the `octocrab::Error` the
/// retry classifier expects.
pub(crate) async fn delete_checked(
    octo: &octocrab::Octocrab,
    route: String,
) -> octocrab::Result<()> {
    let response = octo._delete(route, None::<&()>).await?;
    octocrab::map_github_error(response).await.map(drop)
}

#[cfg(test)]
mod tests {
    //! End-to-end proof that the `RetryAfterLayer` actually captures the
    //! server's `Retry-After` header through the FULL production middleware
    //! stack built by [`build_octocrab_client`], in addition to writing the
    //! capture directly (which the `secondary_rate_limit.rs` unit tests do).
    //!
    //! This is the test the layer-order comment in `build_octocrab_client`
    //! depends on: any reordering that moved `RetryAfterLayer` outside
    //! octocrab's error-mapping (which strips response headers) would make
    //! the capture silently read 0, and this test would catch it.
    use super::*;
    use anodizer_core::config::GitHubUrlsConfig;
    use anodizer_core::test_helpers::responder::spawn_oneshot_http_responder;
    use std::time::Duration;

    /// A policy with a 2 s read and write limit.
    const TWO_SECONDS: anodizer_core::http::UploadPolicy = anodizer_core::http::UploadPolicy {
        connect: Duration::from_secs(1),
        idle: Duration::from_secs(2),
        answer: Duration::from_secs(2),
        min_rate: 1,
    };

    /// Post `body_len` bytes through a connector bounded by [`TWO_SECONDS`]
    /// to a server that reads the body 64 KiB every `read_gap` (never, when
    /// `None`) and answers 201 once it has read it all.
    async fn post_to_a_slow_reader(
        body_len: usize,
        read_gap: Option<Duration>,
    ) -> (Duration, Result<http::StatusCode, String>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let Some(gap) = read_gap else {
                tokio::time::sleep(Duration::from_secs(30)).await;
                return;
            };
            let mut buf = vec![0u8; 64 * 1024];
            let mut total = 0usize;
            while total < body_len {
                match stream.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(n) => total += n,
                }
                tokio::time::sleep(gap).await;
            }
            let _ = stream
                .write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n")
                .await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let connector = upload_connector(
            hyper_util::client::legacy::connect::HttpConnector::new(),
            &TWO_SECONDS,
        );
        let client =
            hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
                .build::<_, String>(connector);
        let request = http::Request::post(format!("http://{addr}/upload"))
            .body("a".repeat(body_len))
            .unwrap();
        let started = std::time::Instant::now();
        let result = client.request(request).await;
        (
            started.elapsed(),
            result.map(|r| r.status()).map_err(|e| format!("{e:?}")),
        )
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_asset_upload_longer_than_the_read_limit_succeeds_while_its_bytes_move() {
        // 64 KiB every 10 ms is about 6.4 MB/s, so 32 MiB takes about 5 s,
        // more than twice the 2 s read limit.
        let (elapsed, result) =
            post_to_a_slow_reader(32 * 1024 * 1024, Some(Duration::from_millis(10))).await;
        assert_eq!(result, Ok(http::StatusCode::CREATED), "after {elapsed:?}");
        assert!(elapsed > Duration::from_secs(2), "{elapsed:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_asset_upload_the_server_stops_reading_ends_at_the_limit() {
        let (elapsed, result) = post_to_a_slow_reader(32 * 1024 * 1024, None).await;
        let err = result.expect_err("a server that reads nothing ends the upload");
        assert!(err.contains("TimedOut"), "{err}");
        assert!(elapsed < Duration::from_secs(6), "{elapsed:?}");
    }

    #[tokio::test]
    async fn retry_after_header_is_captured_through_the_layer_stack() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        // A 403 secondary-RL response carrying `Retry-After: 90`. octocrab's
        // error mapping discards the header when it builds the typed error, so
        // the only way `capture` ends up non-zero is the `RetryAfterLayer`
        // reading it off the raw response first.
        let body = r#"{"message":"You have exceeded a secondary rate limit","documentation_url":"https://docs.github.com/rest/overview/resources-in-the-rest-api#secondary-rate-limits"}"#;
        let resp = Box::leak(
            format!(
                "HTTP/1.1 403 Forbidden\r\n\
                 Content-Type: application/json\r\n\
                 Retry-After: 90\r\n\
                 Content-Length: {}\r\n\
                 \r\n\
                 {body}",
                body.len()
            )
            .into_boxed_str(),
        );
        let (addr, _calls) = spawn_oneshot_http_responder(vec![resp]);

        let github_urls = Some(GitHubUrlsConfig {
            api: Some(format!("http://{addr}/")),
            upload: Some(format!("http://{addr}/")),
            download: Some(format!("http://{addr}/")),
            skip_tls_verify: None,
        });
        let (octo, capture) =
            build_octocrab_client("test-token", &github_urls).expect("build client");

        assert!(
            capture.get().is_none(),
            "capture must start empty (no response seen yet)"
        );

        // The request errors (403), but the layer must have captured the
        // header before octocrab stripped it.
        let _ = octo
            .get::<serde_json::Value, _, _>("/test", None::<&()>)
            .await
            .expect_err("403 must be returned as an error");

        assert_eq!(
            capture.get(),
            Some(Duration::from_secs(90)),
            "RetryAfterLayer must capture `Retry-After: 90` through the full stack"
        );
    }

    /// octocrab's typed delete helpers ignore the response status; the
    /// shared [`delete_checked`] does not, so a 403 on a DELETE is the error
    /// the retry classifier reads, and a 204 is `Ok`.
    #[tokio::test]
    async fn delete_checked_reads_the_status_the_typed_helpers_ignore() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        let forbidden = r#"{"message":"Resource not accessible by integration"}"#;
        let resp_403 = Box::leak(
            format!(
                "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{forbidden}",
                forbidden.len()
            )
            .into_boxed_str(),
        );
        let resp_204: &'static str = "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n";
        let (addr, calls) = spawn_oneshot_http_responder(vec![resp_403, resp_204]);
        let github_urls = Some(GitHubUrlsConfig {
            api: Some(format!("http://{addr}/")),
            upload: Some(format!("http://{addr}/")),
            download: Some(format!("http://{addr}/")),
            skip_tls_verify: None,
        });
        let (octo, _capture) =
            build_octocrab_client("test-token", &github_urls).expect("build client");

        let err = delete_checked(&octo, "/repos/o/r/releases/assets/1".to_string())
            .await
            .expect_err("a 403 on the DELETE is an error");
        match err {
            octocrab::Error::GitHub { source, .. } => {
                assert_eq!(source.status_code.as_u16(), 403);
                assert_eq!(source.message, "Resource not accessible by integration");
            }
            other => panic!("expected a GitHub error, got {other:?}"),
        }
        delete_checked(&octo, "/repos/o/r/releases/assets/2".to_string())
            .await
            .expect("a 204 is a completed delete");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// Every GitHub DELETE in this crate goes through [`delete_checked`]:
    /// octocrab's typed `releases().delete` / `release_assets().delete`
    /// return `Ok` on any status, and the raw `_delete` they wrap returns the
    /// response unread, so a production body spelling any of the three is a
    /// delete whose failure nobody reads.
    #[test]
    fn every_github_delete_reads_its_status() {
        use anodizer_core::test_helpers::test_sources::{production_half, rust_sources};
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut callers = Vec::new();
        for path in rust_sources(&src) {
            let text = std::fs::read_to_string(&path).expect("read source");
            let prod: String = production_half(&text).split_whitespace().collect();
            let is_definition = path.ends_with("github/client.rs");
            assert!(
                !prod.contains(".releases().delete(")
                    && !prod.contains(".release_assets().delete(")
                    && (is_definition || !prod.contains("._delete(")),
                "{}: an octocrab delete that never reads its status; call delete_checked",
                path.display()
            );
            for _ in 0..prod.matches("delete_checked(").count() {
                callers.push(path.display().to_string());
            }
        }
        callers.sort();
        // The definition, the asset delete, the draft-release delete and the
        // retention release and tag deletes.
        assert_eq!(
            callers.len(),
            5,
            "the GitHub delete population moved; delete_checked is called from: {callers:?}"
        );
    }

    /// A writer taking every byte of a call or only the first 1000,
    /// alternately, recording the length of each call it is handed.
    #[derive(Default)]
    struct Recorder {
        calls: Vec<usize>,
        bytes: Vec<u8>,
    }

    impl Recorder {
        fn take(&mut self, bufs: &[std::io::IoSlice<'_>]) -> usize {
            let offered: usize = bufs.iter().map(|b| b.len()).sum();
            self.calls.push(offered);
            let mut room = if self.calls.len().is_multiple_of(2) {
                1000
            } else {
                offered
            };
            let taken = room.min(offered);
            for buf in bufs {
                let n = buf.len().min(room);
                self.bytes.extend_from_slice(&buf[..n]);
                room -= n;
            }
            taken
        }
    }

    impl hyper::rt::Write for Recorder {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Ok(self.take(&[std::io::IoSlice::new(buf)])))
        }

        fn poll_write_vectored(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            bufs: &[std::io::IoSlice<'_>],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Ok(self.take(bufs)))
        }

        fn is_write_vectored(&self) -> bool {
            true
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    fn written(
        io: &mut CappedIo<Recorder>,
        bufs: &[std::io::IoSlice<'_>],
        vectored: bool,
    ) -> usize {
        use hyper::rt::Write as _;
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let pinned = std::pin::Pin::new(io);
        let poll = if vectored {
            pinned.poll_write_vectored(&mut cx, bufs)
        } else {
            pinned.poll_write(&mut cx, &bufs[0])
        };
        match poll {
            std::task::Poll::Ready(Ok(n)) => n,
            other => panic!("the recorder answers every write: {other:?}"),
        }
    }

    #[test]
    fn every_write_reaching_the_connection_is_at_most_the_cap_and_keeps_the_bytes_in_order() {
        let body: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();

        let mut plain = CappedIo(Recorder::default());
        let mut sent = 0;
        while sent < body.len() {
            sent += written(&mut plain, &[std::io::IoSlice::new(&body[sent..])], false);
        }

        // Slices of 40 KiB, 40 KiB and the rest: the second straddles the cap.
        let mut vectored = CappedIo(Recorder::default());
        let (a, rest) = body.split_at(40 * 1024);
        let (b, c) = rest.split_at(40 * 1024);
        let mut slices = [
            std::io::IoSlice::new(a),
            std::io::IoSlice::new(b),
            std::io::IoSlice::new(c),
        ];
        let mut remaining = &mut slices[..];
        while !remaining.is_empty() {
            let n = written(&mut vectored, remaining, true);
            std::io::IoSlice::advance_slices(&mut remaining, n);
        }

        for (name, io) in [("poll_write", &plain), ("poll_write_vectored", &vectored)] {
            let recorder = &io.0;
            assert!(
                recorder.calls.iter().all(|&n| n <= MAX_WRITE),
                "{name}: a call past {MAX_WRITE} bytes reached the connection: {:?}",
                recorder.calls
            );
            assert!(
                recorder.bytes == body,
                "{name}: the bytes arrive whole and in order"
            );
        }
        assert_eq!(
            plain.0.calls.first(),
            Some(&MAX_WRITE),
            "a write longer than the cap is cut at it"
        );
        assert_eq!(
            vectored.0.calls.first(),
            Some(&(40 * 1024)),
            "the slice straddling the cap waits for the next call"
        );
    }

    /// A write handed empty slices before one longer than the cap writes
    /// the capped part of that slice, and one handed only empty slices
    /// writes nothing and reaches no connection.
    #[test]
    fn leading_empty_slices_are_passed_over_before_the_cap_is_applied() {
        let body: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        let mut io = CappedIo(Recorder::default());
        let slices = [
            std::io::IoSlice::new(&[]),
            std::io::IoSlice::new(&[]),
            std::io::IoSlice::new(&body),
        ];
        assert_eq!(written(&mut io, &slices, true), MAX_WRITE);
        assert_eq!(io.0.bytes, body[..MAX_WRITE]);

        let mut idle = CappedIo(Recorder::default());
        let empty = [std::io::IoSlice::new(&[]), std::io::IoSlice::new(&[])];
        assert_eq!(written(&mut idle, &empty, true), 0);
        assert!(idle.0.calls.is_empty(), "{:?}", idle.0.calls);
    }
}
