//! Shared in-process HTTP responder for unit tests across the workspace.
//!
//! **All test HTTP responders MUST use this helper.** Inline duplicates
//! have a known race; see commit `45a8e78` (chocolatey CI flake) and the
//! workspace-wide centralization that followed it.
//!
//! ## History
//!
//! Originally each consumer crate had a near-identical inline
//! `spawn_oneshot_http_responder` (≈11 copies across `stage-publish`,
//! `stage-release`, `stage-changelog`, `cli`, and `core`). All of them
//! shared the same race: read one 8–16 KiB chunk (or time out at 500 ms),
//! write the canned response, and close the connection — without first
//! consuming the client's full HTTP request body.
//!
//! On slow CI runners (notably `ubuntu-latest` and `macos-latest` under
//! load) the responder could close the socket while the client was still
//! uploading its multipart request body. The client then saw
//! `BrokenPipe` / `Connection reset` on its next write, interpreted that
//! as a transport-layer failure (NOT an HTTP 503/401), and the
//! surrounding retry loop exhausted itself on the drain-phase 503s. That
//! manifested as intermittent test failures with `counter == 4` and an
//! "attempt 4" error message — observed in tests such as
//! `chocolatey::package::tests::push_nupkg_*` and
//! `github::secondary_rate_limit::*`.
//!
//! ## The fix
//!
//! Read the full HTTP request (request line + headers up to the
//! `\r\n\r\n` terminator, then exactly `Content-Length` bytes of body)
//! before writing the response. If `Content-Length` is missing or
//! unparseable, fall back to a best-effort body drain bounded by a generous
//! deadline. Per-connection read timeout is also bumped from 500 ms to
//! 5 s since 500 ms is too tight for scheduling jitter on shared CI
//! runners.
//!
//! ## Feature gating
//!
//! This module is part of `crate::test_helpers`, which is gated behind
//! the `test-helpers` Cargo feature. Sibling crates pull it in as:
//!
//! ```toml
//! [dev-dependencies]
//! anodizer-core = { workspace = true, features = ["test-helpers"] }
//! ```
//!
//! and call it from `#[cfg(test)]` modules:
//!
//! ```rust,ignore
//! use anodizer_core::test_helpers::responder::spawn_oneshot_http_responder;
//!
//! let (addr, calls) = spawn_oneshot_http_responder(vec![
//!     "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n",
//!     "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok",
//! ]);
//! ```

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// Per-connection read timeout. 5 seconds is wildly generous for a
/// localhost loopback but tolerates CI scheduling jitter (the previous
/// 500 ms timeout occasionally fired on cold-started `ubuntu-latest` and
/// `macos-latest` runners). The test still completes in a few ms on the
/// happy path because the loop breaks as soon as the full request has been
/// read.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Hard ceiling on how long a single request read may take, in case a
/// pathological client never sends `\r\n\r\n`. Same generous bound as
/// `READ_TIMEOUT`.
const REQUEST_READ_DEADLINE: Duration = Duration::from_secs(5);

/// A canned HTTP response with a correct `Content-Length`, for
/// [`spawn_oneshot_http_responder`]'s `&'static str` queue.
///
/// The string is leaked, which is what makes it `'static`: fine in a test
/// process, never on a production path. Callers had each carried their own
/// copy of this two-line `format!`, and a copy that miscounts the body length
/// hangs the client until its read timeout instead of failing the assertion.
///
/// ```
/// # use anodizer_core::test_helpers::responder::canned_http_response;
/// assert_eq!(
///     canned_http_response("404 Not Found", ""),
///     "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"
/// );
/// ```
pub fn canned_http_response(status_line: &str, body: &str) -> &'static str {
    Box::leak(
        format!(
            "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_boxed_str(),
    )
}

/// Bind an ephemeral-port TCP listener and serve `responses` in order,
/// one per accepted connection, then enter a brief drain phase that
/// soaks up any in-flight retries the client may have initiated before
/// its loop noticed it had a success.
///
/// Returns the bound address and a counter that increments **only for
/// the canned `responses`** — drain-phase straggler connections are
/// served but NOT counted, so tests can assert
/// `counter.load() == <expected attempts>` without false positives from
/// over-eager client middleware (e.g. octocrab's tower retry layer
/// connecting more times than the user-level policy permits).
///
/// To serve the same response N times (e.g. when a retrying client is
/// expected to make N attempts), pass `vec![resp; n]`.
pub fn spawn_oneshot_http_responder(responses: Vec<&'static str>) -> (SocketAddr, Arc<AtomicU32>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local_addr");
    let counter = Arc::new(AtomicU32::new(0));
    spawn_serve_thread(listener, counter.clone(), responses);
    (addr, counter)
}

/// Bind an ephemeral-port listener that accepts every connection and never
/// answers, holding each socket open, so a test can show that a request's
/// time limit ends the wait. The thread lives to the end of the test binary.
pub fn spawn_silent_listener() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local_addr");
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming() {
            held.push(stream);
        }
    });
    addr
}

/// Like [`spawn_oneshot_http_responder`], but the response queue is built
/// AFTER the listener binds, via `make_responses(addr)`. Use this when a
/// canned response must embed the responder's own URL — e.g. a Cloudsmith
/// `files/create` body whose `upload_url` points the follow-up presigned
/// upload back at this same responder.
///
/// Owned `String` responses (rather than `&'static str`) so the closure can
/// `format!` the bound address in. Same one-per-connection serving + drain
/// semantics and the same call counter (canned responses only).
pub fn spawn_oneshot_http_responder_with<F>(make_responses: F) -> (SocketAddr, Arc<AtomicU32>)
where
    F: FnOnce(SocketAddr) -> Vec<String>,
{
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local_addr");
    let responses = make_responses(addr);
    let counter = Arc::new(AtomicU32::new(0));
    spawn_serve_thread(listener, counter.clone(), responses);
    (addr, counter)
}

/// Like [`spawn_oneshot_http_responder`], but each response is raw bytes, so a
/// test can serve a document that is not valid UTF-8 — a container manifest
/// with a binary byte in it, whose content digest is the SHA-256 over exactly
/// the bytes served.
pub fn spawn_oneshot_http_responder_bytes(responses: Vec<Vec<u8>>) -> (SocketAddr, Arc<AtomicU32>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local_addr");
    let counter = Arc::new(AtomicU32::new(0));
    spawn_serve_thread(listener, counter.clone(), responses);
    (addr, counter)
}

/// Serve `responses` one-per-connection (incrementing `counter` per canned
/// response), then enter a drain phase. Generic over `AsRef<[u8]>` so the
/// `&'static str`, owned-`String` and raw-byte spawners all delegate here; a
/// response body is written verbatim, so a manifest that is not valid UTF-8
/// reaches the client byte for byte.
///
/// Drain phase — soak up any in-flight connect attempts that the client may
/// have initiated before its retry returned success. Without this, a stray
/// SYN arriving after the listener is dropped sees `Connection refused (os
/// error 111)` on Linux and the test goes flaky on slow CI runners. Accepting
/// continues briefly and serves any straggler an empty 503; the client logic
/// (which has already returned success) ignores it. Drain-phase connections
/// are NOT counted: tests assert `counter.load() == <canned attempts>` and an
/// over-eager client middleware (e.g. octocrab's tower retry layer making
/// extra connects beyond the user-level retry policy) must not inflate that
/// assertion.
fn spawn_serve_thread<R: AsRef<[u8]> + Send + 'static>(
    listener: TcpListener,
    counter: Arc<AtomicU32>,
    responses: Vec<R>,
) {
    spawn_serve_thread_capturing(listener, counter, responses, None)
}

/// [`spawn_serve_thread`] with an optional sink that collects each served
/// request's raw bytes, in order, for header assertions across a sequence of
/// asks (an authentication challenge and the authorized re-ask behind it).
fn spawn_serve_thread_capturing<R: AsRef<[u8]> + Send + 'static>(
    listener: TcpListener,
    counter: Arc<AtomicU32>,
    responses: Vec<R>,
    captured: Option<Arc<std::sync::Mutex<Vec<String>>>>,
) {
    std::thread::spawn(move || {
        for resp in responses.iter() {
            let (stream, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(_) => return,
            };
            counter.fetch_add(1, Ordering::SeqCst);
            serve_one_capturing(stream, resp.as_ref(), captured.as_deref());
        }
        let _ = listener.set_nonblocking(true);
        let drain_deadline = Instant::now() + Duration::from_millis(250);
        while Instant::now() < drain_deadline {
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    serve_one(
                        stream,
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n",
                    );
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
}

/// Like [`spawn_oneshot_http_responder_with`], but every served request's raw
/// bytes are recorded in order so a caller can assert what each ask carried —
/// an authentication challenge and the authorized re-ask behind it, for
/// instance.
pub fn spawn_capturing_http_responder_with<F>(
    make_responses: F,
) -> (SocketAddr, Arc<std::sync::Mutex<Vec<String>>>)
where
    F: FnOnce(SocketAddr) -> Vec<String>,
{
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local_addr");
    let responses = make_responses(addr);
    let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
    spawn_serve_thread_capturing(
        listener,
        Arc::new(AtomicU32::new(0)),
        responses,
        Some(captured.clone()),
    );
    (addr, captured)
}

/// Capture the first request bytes and reply with a canned response so a
/// caller can assert specific headers were sent verbatim. Serves
/// **exactly one** connection (no retry/drain phase) — pair with a test
/// that issues a single HTTP request.
///
/// Returns the bound address and a `Mutex<String>` that holds the raw
/// request bytes (request line + headers + as much of the body as fit
/// in the first read chunk after the headers — sufficient for header
/// assertions, which is the only documented use).
///
/// Like [`spawn_oneshot_http_responder`], this consumes the full HTTP
/// request before writing the response so the client never sees
/// `BrokenPipe` on its body write.
pub fn spawn_request_capturing_responder(
    response: &'static str,
) -> (SocketAddr, Arc<std::sync::Mutex<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local_addr");
    let captured = Arc::new(std::sync::Mutex::new(String::new()));
    let captured_inner = captured.clone();
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
            let request_bytes = consume_request_capturing(&mut stream);
            *captured_inner.lock().unwrap() = String::from_utf8_lossy(&request_bytes).to_string();
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    });
    (addr, captured)
}

/// The read limit of a client reading [`spawn_slow_five_byte_body`]: longer
/// than any one gap of the body, shorter than the whole of it.
pub const SLOW_BODY_READ_LIMIT: Duration = Duration::from_millis(500);

/// How soon a read under [`SLOW_BODY_READ_LIMIT`] of a body that stops
/// moving ends: the limit, plus 300 ms for the host to wake the reader.
pub const STALLED_BODY_ENDS_WITHIN: Duration =
    Duration::from_millis(SLOW_BODY_READ_LIMIT.as_millis() as u64 + 300);

/// A body of five `7` bytes, one every 150 ms behind `head`: it moves for
/// 750 ms, longer than [`SLOW_BODY_READ_LIMIT`], while each read waits
/// 150 ms plus the host's wake-up delay. The 350 ms left under the limit
/// is three times the mean delay of a 20 ms sleep measured on a loaded
/// macOS runner (about 110 ms).
pub fn spawn_slow_five_byte_body(head: &'static str) -> SocketAddr {
    spawn_trickling_http_responder(head, 1, 5, Duration::from_millis(150))
}

/// Answer one request with `head` (a status line and headers, ending in a
/// blank line), then send the body as `chunks` pieces of `chunk` bytes of
/// `7`, `gap` apart, and close: a download whose body keeps moving for
/// `chunks * gap`.
///
/// Piece `i` is sent `i * gap` after the first, so a sleep that wakes late
/// on a loaded host delays the pieces after it only until the schedule
/// catches up, and the body keeps its average rate.
pub fn spawn_trickling_http_responder(
    head: &'static str,
    chunk: usize,
    chunks: usize,
    gap: Duration,
) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local_addr");
    std::thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
        consume_request_capturing(&mut stream);
        let head = force_connection_close(head.as_bytes()).into_owned();
        if stream.write_all(&head).is_err() {
            return;
        }
        let piece = vec![7u8; chunk];
        let first = Instant::now();
        for sent in 1..=chunks {
            if stream
                .write_all(&piece)
                .and_then(|()| stream.flush())
                .is_err()
            {
                return;
            }
            let next = first + gap * u32::try_from(sent).unwrap_or(u32::MAX);
            std::thread::sleep(next.saturating_duration_since(Instant::now()));
        }
        let _ = stream.shutdown(std::net::Shutdown::Both);
    });
    addr
}

/// Consume one HTTP request from `stream` (headers + Content-Length-
/// bound body), then write `resp`, flush, and shut down both halves of
/// the connection.
///
/// The full-request read is the fix for the v0.3.0 CI flake: closing
/// the socket before the client has finished uploading its request body
/// raced the client's send buffer and produced `BrokenPipe` on the
/// client side, which was then mis-classified as a transport-layer
/// failure and triggered a spurious retry.
fn serve_one(stream: TcpStream, resp: &[u8]) {
    serve_one_capturing(stream, resp, None);
}

/// [`serve_one`], recording the consumed request into `captured` when one is
/// given.
fn serve_one_capturing(
    mut stream: TcpStream,
    resp: &[u8],
    captured: Option<&std::sync::Mutex<Vec<String>>>,
) {
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    let request = consume_request_capturing(&mut stream);
    if let Some(sink) = captured {
        sink.lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(String::from_utf8_lossy(&request).to_string());
    }
    let resp = force_connection_close(resp);
    let _ = stream.write_all(&resp);
    let _ = stream.flush();
    let _ = stream.shutdown(std::net::Shutdown::Both);
}

/// Inject `Connection: close` into `resp`'s header block (unless it already
/// carries a `Connection:` header) so a pooling HTTP client never reuses the
/// connection for a follow-up request.
///
/// The responder serves exactly one response per accepted connection (see
/// [`spawn_serve_thread`]). A keep-alive client (reqwest pools per-client)
/// can race to reuse the connection from response *N* for request *N+1*,
/// but the responder has already closed that socket and moved on to its next
/// `accept()` — the client then sees `connection closed before message
/// completed` non-deterministically under CI scheduling load. Advertising
/// `Connection: close` makes the client retire the socket after each
/// response and dial a fresh one, matching the one-response-per-connection
/// contract. Real servers keep-alive; a single-shot test double must not.
fn force_connection_close(resp: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    // Split status line from the rest at the first CRLF; every canned
    // response is a well-formed HTTP/1.1 message starting with a status line.
    let Some(crlf) = resp.windows(2).position(|w| w == b"\r\n") else {
        return std::borrow::Cow::Borrowed(resp);
    };
    let (status_line, rest) = (&resp[..crlf], &resp[crlf + 2..]);
    // Header names are case-insensitive (RFC 7230); only inspect the header
    // block (everything up to the blank line) so a `Connection:` substring in
    // the body can't suppress the injection.
    let header_block = &rest[..find_double_crlf(rest).unwrap_or(rest.len())];
    if header_block
        .split(|b| *b == b'\n')
        .filter_map(|line| line.iter().position(|b| *b == b':').map(|at| &line[..at]))
        .any(|name| name.trim_ascii().eq_ignore_ascii_case(b"connection"))
    {
        return std::borrow::Cow::Borrowed(resp);
    }
    let mut out = Vec::with_capacity(resp.len() + 21);
    out.extend_from_slice(status_line);
    out.extend_from_slice(b"\r\nConnection: close\r\n");
    out.extend_from_slice(rest);
    std::borrow::Cow::Owned(out)
}

/// Read the full HTTP request from `stream`: headers up to the first
/// `\r\n\r\n`, then exactly `Content-Length` bytes of body if that header is
/// present, and return the bytes consumed so a caller can assert on the
/// request that was sent. Best-effort and fully fault-tolerant — any I/O
/// error or timeout simply ends the read; nothing propagates.
fn consume_request_capturing(stream: &mut TcpStream) -> Vec<u8> {
    let deadline = Instant::now() + REQUEST_READ_DEADLINE;
    let mut accum: Vec<u8> = Vec::with_capacity(8 * 1024);
    let mut chunk = [0u8; 8 * 1024];

    let header_end = loop {
        if Instant::now() >= deadline {
            return accum;
        }
        match stream.read(&mut chunk) {
            Ok(0) => return accum,
            Ok(n) => {
                accum.extend_from_slice(&chunk[..n]);
                if let Some(pos) = find_double_crlf(&accum) {
                    break pos + 4;
                }
                if accum.len() > 1 << 20 {
                    return accum;
                }
            }
            Err(_) => return accum,
        }
    };

    let content_length = parse_content_length(&accum[..header_end]);
    let already_have = accum.len() - header_end;
    let Some(total_body) = content_length else {
        return accum;
    };

    if already_have >= total_body {
        return accum;
    }
    let mut remaining = total_body - already_have;
    while remaining > 0 {
        if Instant::now() >= deadline {
            return accum;
        }
        let want = remaining.min(chunk.len());
        match stream.read(&mut chunk[..want]) {
            Ok(0) => return accum,
            Ok(n) => {
                accum.extend_from_slice(&chunk[..n]);
                remaining -= n;
            }
            Err(_) => return accum,
        }
    }
    accum
}

/// Find the byte offset of the first `\r\n\r\n` in `buf`, returning the
/// index of the first byte of that sequence. Naive scan is fine — the
/// inputs are tiny HTTP headers.
fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

/// Parse the `Content-Length` header value from a raw HTTP header
/// block (everything up to and including the terminating `\r\n\r\n`).
/// Case-insensitive on the header name; the value is trimmed and
/// parsed as a `usize`. Returns `None` if absent or unparseable.
fn parse_content_length(header_block: &[u8]) -> Option<usize> {
    // Header block is ASCII per RFC 7230 (header field names are
    // tokens; values are visible ASCII + obs-text). Lossy decode is
    // safe for the parse — any non-ASCII byte would not match the
    // ASCII-lowercased prefix anyway.
    let as_str = std::str::from_utf8(header_block).ok()?;
    for line in as_str.split("\r\n") {
        // Skip the request line (no colon), blank lines, and any
        // malformed header line. `continue` rather than `?` so a
        // colon-less line doesn't short-circuit the whole scan.
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            return value.trim().parse::<usize>().ok();
        }
    }
    None
}

#[cfg(test)]
mod self_tests {
    use super::*;

    #[test]
    fn find_double_crlf_locates_header_terminator() {
        // "GET / HTTP/1.1" = 14 bytes, "\r\n" = 16, "Host: x" = 23,
        // then "\r\n\r\n" starts at offset 23.
        let buf = b"GET / HTTP/1.1\r\nHost: x\r\n\r\nbody";
        assert_eq!(find_double_crlf(buf), Some(23));
    }

    #[test]
    fn find_double_crlf_returns_none_when_absent() {
        assert_eq!(find_double_crlf(b"GET / HTTP/1.1\r\nHost: x\r\n"), None);
    }

    #[test]
    fn parse_content_length_case_insensitive() {
        let hdr = b"PUT / HTTP/1.1\r\nHost: x\r\nContent-Length: 42\r\n\r\n";
        assert_eq!(parse_content_length(hdr), Some(42));
        let hdr = b"PUT / HTTP/1.1\r\nHost: x\r\ncontent-length: 7\r\n\r\n";
        assert_eq!(parse_content_length(hdr), Some(7));
    }

    #[test]
    fn parse_content_length_missing_returns_none() {
        let hdr = b"GET / HTTP/1.1\r\nHost: x\r\n\r\n";
        assert_eq!(parse_content_length(hdr), None);
    }

    #[test]
    fn parse_content_length_unparseable_returns_none() {
        let hdr = b"PUT / HTTP/1.1\r\nContent-Length: chunked\r\n\r\n";
        assert_eq!(parse_content_length(hdr), None);
    }

    #[test]
    fn force_connection_close_injects_header_after_status_line() {
        let resp = b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n";
        assert_eq!(
            force_connection_close(resp).as_ref(),
            b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n".as_slice()
        );
    }

    #[test]
    fn force_connection_close_is_noop_when_header_present() {
        // Case-insensitive: an existing `connection:` header suppresses the
        // injection so the responder never emits a duplicate.
        let resp = b"HTTP/1.1 200 OK\r\nconnection: keep-alive\r\nContent-Length: 0\r\n\r\n";
        assert!(matches!(
            force_connection_close(resp),
            std::borrow::Cow::Borrowed(_)
        ));
        assert_eq!(force_connection_close(resp).as_ref(), resp.as_slice());
    }

    #[test]
    fn force_connection_close_ignores_connection_token_in_body() {
        // A `Connection:` substring in the BODY must not suppress injection —
        // only the header block (up to the blank line) is inspected.
        let resp = b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\n\r\nConnection: x";
        assert_eq!(
            force_connection_close(resp).as_ref(),
            b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 13\r\n\r\nConnection: x"
                .as_slice()
        );
    }

    /// A body the responder cannot decode as text still reaches the client
    /// byte for byte, so a digest computed over what was served is the digest
    /// of what the test wrote.
    #[test]
    fn a_non_utf8_body_is_served_verbatim() {
        use std::io::{Read, Write};
        use std::net::TcpStream;

        let body = [0xffu8, 0xfe, 0x00, 0x41];
        let mut canned =
            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
        canned.extend_from_slice(&body);
        let (addr, _calls) = spawn_oneshot_http_responder_bytes(vec![canned]);

        let mut stream = TcpStream::connect(addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\n\r\n")
            .expect("write");
        stream.flush().expect("flush");
        let mut got = Vec::new();
        stream.read_to_end(&mut got).expect("read response");
        assert!(got.ends_with(&body), "served body was rewritten: {got:?}");
    }

    /// End-to-end: spin up the responder, send a multipart-ish PUT with
    /// a body that exceeds the initial read chunk, and verify the
    /// canned response comes back intact. Regression test for the
    /// chocolatey CI flake — pre-fix this would race the client's body
    /// send.
    #[test]
    fn responder_consumes_full_body_before_responding() {
        use std::io::{Read, Write};
        use std::net::TcpStream;

        let canned =
            "HTTP/1.1 201 Created\r\nContent-Length: 2\r\nContent-Type: text/plain\r\n\r\nok";
        let (addr, calls) = spawn_oneshot_http_responder(vec![canned]);

        // Body large enough to exceed the 8 KiB read chunk so the
        // responder MUST do >1 read to consume it.
        let body = vec![b'x'; 32 * 1024];
        let body_len = body.len();
        let request = format!(
            "PUT /api/v2/package HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {body_len}\r\n\r\n"
        );

        let mut stream = TcpStream::connect(addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        stream.write_all(request.as_bytes()).expect("write headers");
        stream.write_all(&body).expect("write body");
        stream.flush().expect("flush");

        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .expect("read full response");
        assert!(
            response.starts_with("HTTP/1.1 201 Created"),
            "unexpected response: {response:?}"
        );
        assert!(
            response.ends_with("ok"),
            "unexpected response: {response:?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1, "exactly one accept");
    }

    /// Capturing variant must record the full request line and headers
    /// so a caller can assert e.g. an Authorization header was sent.
    #[test]
    fn capturing_responder_records_request_headers() {
        use std::io::Write;
        use std::net::TcpStream;

        let canned = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
        let (addr, captured) = spawn_request_capturing_responder(canned);

        let request = "GET /search/issues HTTP/1.1\r\n\
                       Host: 127.0.0.1\r\n\
                       Authorization: Bearer secret-token\r\n\
                       Content-Length: 0\r\n\r\n";
        let mut stream = TcpStream::connect(addr).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        stream.write_all(request.as_bytes()).expect("write");
        stream.flush().expect("flush");
        // Give the responder thread a beat to capture+write before the
        // captured buffer is inspected.
        std::thread::sleep(Duration::from_millis(50));
        let _ = stream.shutdown(std::net::Shutdown::Both);

        // Poll briefly for the capture (the responder writes the
        // captured string from a worker thread).
        let deadline = Instant::now() + Duration::from_secs(2);
        let captured_str = loop {
            let s = captured.lock().unwrap().clone();
            if !s.is_empty() || Instant::now() >= deadline {
                break s;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let lower = captured_str.to_ascii_lowercase();
        assert!(
            lower.contains("authorization: bearer secret-token"),
            "captured request missing Authorization: {captured_str:?}"
        );
    }
}
