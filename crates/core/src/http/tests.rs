use super::*;
use crate::test_helpers::test_sources::without_comments;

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
        "1 MiB needs 32 s at the minimum rate, so the 300 s limit is longer"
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
fn a_client_gives_deadlines_for_the_limit_it_was_built_with() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    for limit in [Duration::from_secs(60), Duration::from_secs(300)] {
        let blocking = UPLOAD_POLICY.blocking_builder(limit).build().unwrap();
        let asynchronous = UPLOAD_POLICY.async_builder(limit).build().unwrap();
        for len in [1, 1024 * 1024, 200 * 1024 * 1024] {
            assert_eq!(
                blocking.deadline_for(len),
                UPLOAD_POLICY.deadline_for(len, limit)
            );
            assert_eq!(
                asynchronous.deadline_for(len),
                UPLOAD_POLICY.deadline_for(len, limit)
            );
        }
        assert_eq!(blocking.request_limit(), limit);
    }
}

#[test]
fn a_timeout_set_in_configure_does_not_change_the_clients_limit() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let addr = answering_after(Duration::from_millis(450));
    let client = SHORT
        .blocking_builder(Duration::from_secs(5))
        .configure(|b| b.timeout(Duration::from_millis(200)))
        .build()
        .unwrap();
    assert_eq!(client.request_limit(), Duration::from_secs(5));
    let status = client
        .post(format!("http://{addr}/upload"))
        .body("x")
        .send()
        .expect("the client waits the 5 s request limit; configure's 200 ms has no effect")
        .status();
    assert_eq!(status.as_u16(), 204);
}

#[tokio::test]
async fn a_timeout_set_in_configure_does_not_change_the_async_clients_limit() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let addr = answering_after(Duration::from_millis(450));
    let client = SHORT
        .async_builder(Duration::from_secs(5))
        .configure(|b| b.timeout(Duration::from_millis(200)))
        .build()
        .unwrap();
    assert_eq!(client.request_limit(), Duration::from_secs(5));
    let status = client
        .post(format!("http://{addr}/upload"))
        .body("x")
        .send()
        .await
        .expect("the client waits the 5 s request limit; configure's 200 ms has no effect")
        .status();
    assert_eq!(status.as_u16(), 204);
}

/// The settings a builder was last given, one field per policy setting.
#[derive(Debug, Default, PartialEq, Eq)]
struct Recorded {
    timeout: Option<Duration>,
    connect_timeout: Option<Duration>,
    tcp_keepalive: Option<Duration>,
    tcp_keepalive_interval: Option<Duration>,
    tcp_user_timeout: Option<Duration>,
}

impl PolicySettings for Recorded {
    type Client = Recorded;
    type Error = std::convert::Infallible;
    fn build(self) -> Result<Recorded, std::convert::Infallible> {
        Ok(self)
    }
    fn timeout(self, limit: Duration) -> Self {
        Self {
            timeout: Some(limit),
            ..self
        }
    }
    fn connect_timeout(self, limit: Duration) -> Self {
        Self {
            connect_timeout: Some(limit),
            ..self
        }
    }
    fn tcp_keepalive(self, idle: Duration) -> Self {
        Self {
            tcp_keepalive: Some(idle),
            ..self
        }
    }
    fn tcp_keepalive_interval(self, idle: Duration) -> Self {
        Self {
            tcp_keepalive_interval: Some(idle),
            ..self
        }
    }
    fn tcp_user_timeout(self, idle: Duration) -> Self {
        Self {
            tcp_user_timeout: Some(idle),
            ..self
        }
    }
}

#[test]
fn every_policy_setting_made_in_configure_is_replaced_by_the_policy() {
    let other = Duration::from_secs(600);
    let built = TransferBuilder {
        builder: Recorded::default(),
        policy: SHORT,
        request_limit: Duration::from_secs(5),
    }
    .configure(|_| Recorded {
        timeout: Some(other),
        connect_timeout: Some(other),
        tcp_keepalive: Some(other),
        tcp_keepalive_interval: Some(other),
        tcp_user_timeout: Some(other),
    })
    .with_policy();
    assert_eq!(
        built,
        Recorded {
            timeout: Some(Duration::from_secs(5)),
            connect_timeout: Some(SHORT.connect),
            tcp_keepalive: Some(SHORT.idle),
            tcp_keepalive_interval: Some(SHORT.idle),
            tcp_user_timeout: Some(SHORT.idle),
        }
    );
}

#[test]
fn the_built_client_has_every_policy_setting_over_what_configure_set() {
    let other = Duration::from_secs(600);
    let client = TransferBuilder {
        builder: Recorded::default(),
        policy: SHORT,
        request_limit: Duration::from_secs(5),
    }
    .configure(|_| Recorded {
        timeout: Some(other),
        connect_timeout: Some(other),
        tcp_keepalive: Some(other),
        tcp_keepalive_interval: Some(other),
        tcp_user_timeout: Some(other),
    })
    .build()
    .unwrap();
    assert_eq!(client.request_limit(), Duration::from_secs(5));
    assert_eq!(
        *client,
        Recorded {
            timeout: Some(Duration::from_secs(5)),
            connect_timeout: Some(SHORT.connect),
            tcp_keepalive: Some(SHORT.idle),
            tcp_keepalive_interval: Some(SHORT.idle),
            tcp_user_timeout: Some(SHORT.idle),
        }
    );
}

#[test]
fn a_connect_limit_set_in_configure_is_replaced_on_both_reqwest_builders() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let other = Duration::from_secs(600);
    let blocking = SHORT
        .blocking_builder(Duration::from_secs(5))
        .configure(|b| b.connect_timeout(other))
        .with_policy();
    let asynchronous = SHORT
        .async_builder(Duration::from_secs(5))
        .configure(|b| b.connect_timeout(other))
        .with_policy();
    for debug in [format!("{blocking:?}"), format!("{asynchronous:?}")] {
        assert!(
            debug.contains(&format!("connect_timeout: {:?}", SHORT.connect))
                && !debug.contains(&format!("{other:?}")),
            "{debug}"
        );
    }
}

#[test]
fn a_too_slow_error_spells_each_count_for_its_number() {
    let one = UploadPolicy {
        min_rate: 1,
        ..UPLOAD_POLICY
    };
    let err = too_slow_error(&one, 1, Duration::from_secs(2));
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    assert_eq!(
        err.to_string(),
        "download slower than 1 byte per second: 1 byte in 2s"
    );
    let err = too_slow_error(&UPLOAD_POLICY, 2, Duration::from_secs(2));
    assert_eq!(
        err.to_string(),
        "download slower than 32768 bytes per second: 2 bytes in 2s"
    );
}

#[test]
fn an_upload_deadline_outlasts_the_clients_request_limit() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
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
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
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
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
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
    let addr =
        crate::test_helpers::responder::spawn_trickling_http_responder(head, chunk, chunks, gap);
    format!("http://{addr}/file")
}

/// A policy whose minimum rate a test can fall below.
const SLOW_MINIMUM: UploadPolicy = UploadPolicy {
    connect: Duration::from_millis(100),
    idle: Duration::from_secs(1),
    answer: Duration::from_millis(300),
    min_rate: 10 * 1024,
};

#[test]
fn a_download_outlasts_the_clients_request_limit() {
    let _offline = crate::test_helpers::network_guard::offline_process_locked();
    let addr = crate::test_helpers::responder::spawn_slow_five_byte_body(
        "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n",
    );
    let url = format!("http://{addr}/file");
    let client = UPLOAD_POLICY
        .blocking_builder(crate::test_helpers::responder::SLOW_BODY_READ_LIMIT)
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
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use crate::test_helpers::responder::SLOW_BODY_READ_LIMIT;
    // 4 KiB every 150 ms, the shared slow body's pace: 27 KiB/s, above the
    // 10 KiB/s minimum, for 900 ms, longer than the read limit.
    let url = trickling(
        "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n",
        4 * 1024,
        6,
        Duration::from_millis(150),
    );
    let client = SLOW_MINIMUM
        .blocking_builder(SLOW_BODY_READ_LIMIT)
        .build()
        .unwrap();
    let started = Instant::now();
    let body = client
        .download(client.get(&url))
        .unwrap()
        .bytes()
        .expect("27 KiB/s is above the 10 KiB/s minimum");
    assert_eq!(body.len(), 6 * 4 * 1024);
    assert!(started.elapsed() > SLOW_BODY_READ_LIMIT);
}

#[test]
fn a_download_slower_than_the_minimum_rate_ends() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let url = trickling(
        "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n",
        256,
        200,
        Duration::from_millis(50),
    );
    let client = SLOW_MINIMUM
        .blocking_builder(Duration::from_millis(200))
        .build()
        .unwrap();
    let started = Instant::now();
    let err = client
        .download(client.get(&url))
        .unwrap()
        .bytes()
        .expect_err("5 KiB/s is below the 10 KiB/s minimum");
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "{err}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn a_download_whose_body_stalls_ends_at_the_request_limit() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use crate::test_helpers::responder::{SLOW_BODY_READ_LIMIT, STALLED_BODY_ENDS_WITHIN};
    let url = trickling(
        "HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\n",
        10,
        1,
        Duration::from_secs(30),
    );
    let client = SLOW_MINIMUM
        .blocking_builder(SLOW_BODY_READ_LIMIT)
        .build()
        .unwrap();
    let started = Instant::now();
    let err = client
        .download(client.get(&url))
        .unwrap()
        .bytes()
        .expect_err("a body that stops moving ends");
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "{err}");
    assert_eq!(
        err.to_string(),
        format!("download stalled: no data for {SLOW_BODY_READ_LIMIT:?} after 10 bytes")
    );
    assert!(
        started.elapsed() < STALLED_BODY_ENDS_WITHIN,
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn a_huge_declared_length_does_not_excuse_a_slow_body() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let url = trickling(
        "HTTP/1.1 200 OK\r\nContent-Length: 1099511627776\r\n\r\n",
        256,
        200,
        Duration::from_millis(50),
    );
    let client = SLOW_MINIMUM
        .blocking_builder(Duration::from_millis(200))
        .build()
        .unwrap();
    let started = Instant::now();
    let err = client
        .download(client.get(&url))
        .unwrap()
        .bytes()
        .expect_err("5 KiB/s is below the 10 KiB/s minimum whatever the length says");
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "{err}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn a_download_is_read_up_to_one_byte_past_its_cap() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let url = trickling(
        "HTTP/1.1 200 OK\r\nContent-Length: 4096\r\n\r\n",
        4096,
        1,
        Duration::ZERO,
    );
    let client = SLOW_MINIMUM
        .blocking_builder(Duration::from_secs(5))
        .build()
        .unwrap();
    let mut sink = Vec::new();
    let read = client
        .download(client.get(&url))
        .unwrap()
        .read_to(&mut sink, 100)
        .unwrap();
    assert_eq!((read, sink.len()), (101, 101));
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
        "an e-mail message sent over SMTP",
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
    (
        "crates/stage-publish/src/publisher_preflight.rs",
        "github_pull_request_repo_check_at",
        "an empty JSON object asking whether a pull request may be opened",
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

/// Every argument list of a `needle` call in `body`, `needle` ending in
/// its opening parenthesis.
fn call_args<'a>(body: &'a str, needle: &str) -> Vec<&'a str> {
    body.match_indices(needle)
        .map(|(at, needle)| {
            let args = &body[at + needle.len()..];
            let mut depth = 0usize;
            let end = args
                .char_indices()
                .find(|&(_, c)| match c {
                    '(' | '[' | '{' => {
                        depth += 1;
                        false
                    }
                    ')' | ']' | '}' if depth == 0 => true,
                    ')' | ']' | '}' => {
                        depth -= 1;
                        false
                    }
                    _ => false,
                })
                .map_or(args.len(), |(end, _)| end);
            &args[..end]
        })
        .collect()
}

/// Whether `expr` is a client's one-argument deadline, the whole
/// expression: `client.deadline_for(len)`, `self.client.deadline_for(len)`.
/// The call needs a receiver: a free `deadline_for(len)` is some other
/// function.
fn is_client_deadline(expr: &str) -> bool {
    let expr = expr.trim();
    let Some(at) = expr.find("deadline_for(") else {
        return false;
    };
    let receiver = expr[..at].trim_end();
    let receiver_is_a_path = receiver
        .strip_suffix('.')
        .is_some_and(|path| !path.trim().is_empty())
        && receiver
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '.' || c.is_whitespace());
    let args = call_args(expr, "deadline_for(");
    receiver_is_a_path
        && args.len() == 1
        && !has_two_arguments(args[0])
        && at + "deadline_for(".len() + args[0].len() + 1 == expr.len()
}

/// Whether the `.timeout(` at `at` in `body` takes the client's
/// deadline: the call itself, or a name whose last binding in force at
/// `at` is `let <name> = <client deadline>;`. Any later binding of the
/// name in force at `at` shadows it: another `let`, an `if let` or
/// `while let` pattern, a `for` pattern, a closure parameter (a `|`
/// where a closure can open: after `(`, `[`, `,`, `=`, `{`, `&`, `;`,
/// `:` (a struct field), `>` (a match arm's `=>`), `move`, `return`,
/// `break` (labeled or not) or `async`, so a match alternation or a bitwise or is not
/// one; a `|` right after a closure's parameter list opens the
/// parameters of the closure that is its body, as in `|_| |d| …` or
/// `|| |d| …`) or a
/// `match` arm pattern (one spread over several lines included; a name
/// read only in the arm's `if` guard binds nothing). A binding whose
/// scope has ended before `at` (a closure that has returned, a block
/// that has closed) does not count.
fn takes_client_deadline(body: &str, at: usize, arg: &str) -> bool {
    use crate::test_helpers::test_sources::cached_regex;
    let arg = arg.trim();
    if is_client_deadline(arg) {
        return true;
    }
    if arg.is_empty() || !arg.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return false;
    }
    let name = cached_regex(format!(r"\b{arg}\b"));
    let patterns = [
        (r"\blet\s+([^=;]*)=", Scope::Block),
        (r"\b(?:if|while)\s+let\s+([^=;]*)=", Scope::NextBlock),
        (r"\bfor\s+([^;{]*?)\s+in\b", Scope::NextBlock),
        (
            r"(?:[(\[,={&;:>]|\bmove|\breturn|\bbreak(?:\s+'\w+)?|\basync)\s*((?:\|[^|]*\|\s*)+)",
            Scope::Expression,
        ),
        (r"([^;{}=]*)=>", Scope::Arm),
    ];
    let Some(last) = patterns
        .iter()
        .flat_map(|(pattern, scope)| {
            cached_regex(pattern.to_string())
                .captures_iter(&body[..at])
                .map(move |binding| (binding, *scope))
        })
        .filter(|(binding, scope)| {
            let Some(bound) = binding.get(1) else {
                return false;
            };
            let bound = match scope {
                Scope::Arm => arm_pattern(bound.as_str()),
                _ => bound.as_str(),
            };
            let whole = binding.get(0).map_or(0..0, |whole| whole.range());
            let conditional = *scope == Scope::Block && {
                let before = body[..whole.start].trim_end();
                before.ends_with("if") || before.ends_with("while")
            };
            !conditional && name.is_match(bound) && in_scope(body, whole.end, at, *scope)
        })
        .map(|(binding, _)| binding.get(0).map_or(0, |whole| whole.start()))
        .max()
    else {
        return false;
    };
    body[last..]
        .strip_prefix(&format!("let {arg} = "))
        .and_then(|init| init.find(';').map(|end| &init[..end]))
        .is_some_and(is_client_deadline)
}

/// How far a binding reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// A `let`: to the end of the enclosing block.
    Block,
    /// An `if let`, `while let` or `for` pattern: through the block
    /// that follows it.
    NextBlock,
    /// A closure parameter: to the end of the closure's expression.
    Expression,
    /// A `match` arm pattern: to the end of the arm.
    Arm,
}

/// The pattern of a `match` arm from the text before its `=>`: what
/// follows the last comma outside brackets (the end of the previous
/// arm), without an `if` guard.
fn arm_pattern(text: &str) -> &str {
    let mut depth = 0usize;
    let mut from = 0;
    for (i, c) in text.char_indices() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => from = i + 1,
            _ => {}
        }
    }
    let pattern = &text[from..];
    crate::test_helpers::test_sources::cached_regex(r"\bif\b".to_string())
        .find(pattern)
        .map_or(pattern, |guard| &pattern[..guard.start()])
}

/// Whether a binding whose text ends at `from` is still in force at
/// `at`.
fn in_scope(body: &str, from: usize, at: usize, scope: Scope) -> bool {
    let mut depth = 0usize;
    let mut opened = false;
    for c in body[from..at].chars() {
        match c {
            '(' | '[' | '{' => {
                depth += 1;
                opened |= c == '{';
            }
            ')' | ']' | '}' if depth == 0 => return false,
            ')' | ']' | '}' => {
                depth -= 1;
                if scope == Scope::NextBlock && c == '}' && depth == 0 && opened {
                    return false;
                }
            }
            ';' | ',' if depth == 0 && matches!(scope, Scope::Expression | Scope::Arm) => {
                return false;
            }
            _ => {}
        }
    }
    true
}

/// The span of the request chain that holds the call at `at`: back to
/// the start of its statement and on to its end, stopping at a `;`, a
/// `,` or a block's brace outside any bracket, and at a bracket the
/// chain sits inside. A body constructor inside the argument of
/// `.body(` or `.multipart(` belongs to that call's chain.
fn request_chain(code: &str, at: usize) -> (usize, usize) {
    let bytes = code.as_bytes();
    let mut start = at;
    let mut depth = 0usize;
    while start > 0 {
        let c = bytes[start - 1];
        match c {
            b'}' if depth == 0 => break,
            b')' | b']' | b'}' => depth += 1,
            b'(' | b'[' | b'{' if depth == 0 => {
                let before = &code[..start - 1];
                if c == b'(' && (before.ends_with(".body") || before.ends_with(".multipart")) {
                    start -= 1;
                    continue;
                }
                break;
            }
            b'(' | b'[' | b'{' => depth -= 1,
            b';' | b',' if depth == 0 => break,
            _ => {}
        }
        start -= 1;
    }
    let mut end = start;
    let mut depth = 0usize;
    while end < bytes.len() {
        match bytes[end] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' if depth == 0 => break,
            b')' | b']' | b'}' => depth -= 1,
            b';' | b',' if depth == 0 => break,
            _ => {}
        }
        end += 1;
    }
    (start, end)
}

/// A statement's `let [mut] <name> =` or `<name> =` binding, and the
/// text after it.
fn statement_binding(statement: &str) -> (Option<&str>, &str) {
    use crate::test_helpers::test_sources::cached_regex;
    let statement = statement.trim_start();
    match cached_regex(r"^(?:let\s+(?:mut\s+)?)?(\w+)\s*(?::[^=]*)?=[^=>]".to_string())
        .captures(statement)
    {
        Some(found) => {
            let name = found.get(1).map_or("", |name| name.as_str());
            let init = found.get(0).map_or(0, |whole| whole.end() - 1);
            (Some(name), statement[init..].trim_start())
        }
        None => (None, statement),
    }
}

/// Whether `chain` starts from the name `name`: `name.…`.
fn starts_from(chain: &str, name: &str) -> bool {
    chain
        .strip_prefix(name)
        .is_some_and(|rest| rest.trim_start().starts_with('.'))
}

/// Whether a statement builds a request; a statement that calls
/// `.build()` builds a client.
fn builds_a_request(statement: &str) -> bool {
    !statement.contains(".build()")
        && [
            ".get(",
            ".put(",
            ".post(",
            ".patch(",
            ".delete(",
            ".head(",
            ".request(",
            ".try_clone()",
            ".body(",
            ".multipart(",
        ]
        .iter()
        .any(|call| statement.contains(call))
}

/// The `.timeout(` calls of statements after `from` that carry on the
/// request bound to `name`: `name.timeout(…)`, `name = name.timeout(…)`
/// and `let name = name.timeout(…)`, and the same for a request moved
/// or copied to another name by `let copy = name…;` with no `.send(`
/// (`let r2 = name;`, `let r2 = name.header(…);`,
/// `let r2 = name.try_clone()…;`). reqwest keeps the last timeout set
/// on a request, so each of these replaces an earlier one. A `let` of
/// the name, or an assignment `name = …`, to anything else ends the
/// request.
fn later_timeouts(code: &str, name: &str, from: usize) -> Vec<usize> {
    use crate::test_helpers::test_sources::cached_regex;
    let mut found = Vec::new();
    let mut done = from;
    for word in cached_regex(format!(r"\b{name}\b")).find_iter(&code[from..]) {
        let at = from + word.start();
        if at < done {
            continue;
        }
        let (start, end) = request_chain(code, at);
        done = end.max(at + 1);
        if start < from {
            continue;
        }
        let (bound, init) = statement_binding(&code[start..end]);
        let moved = init.trim_end() == name;
        if !moved && !starts_from(init, name) {
            if bound == Some(name) {
                break;
            }
            continue;
        }
        found.extend(
            code[start..end]
                .match_indices(".timeout(")
                .map(|(found, _)| start + found),
        );
        if let Some(copy) = bound.filter(|copy| *copy != name)
            && !init.contains(".send(")
        {
            found.extend(later_timeouts(code, copy, end));
        }
    }
    found
}

/// The `.timeout(` calls of the request whose chain holds the call at
/// `at`, with their offsets in `code`. A chain that starts from a name
/// last bound by `let <name> = <chain>;` takes that chain's timeouts
/// too, so a request built in one statement and sent in another is one
/// request. A request bound to a name takes the timeouts of the later
/// statements that carry on with it (`later_timeouts`).
fn request_timeouts(code: &str, at: usize) -> Vec<usize> {
    use crate::test_helpers::test_sources::cached_regex;
    let (start, end) = request_chain(code, at);
    let mut timeouts: Vec<usize> = code[start..end]
        .match_indices(".timeout(")
        .map(|(found, _)| start + found)
        .collect();
    let statement = &code[start..end];
    let (bound, chain) = statement_binding(statement);
    if let Some(name) = bound
        && builds_a_request(statement)
    {
        timeouts.extend(later_timeouts(code, name, end));
    }
    let receiver: String = chain
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    if !receiver.is_empty()
        && chain[receiver.len()..].trim_start().starts_with('.')
        && let Some(binding) = cached_regex(format!(r"\blet\s+(?:mut\s+)?{receiver}\s*=\s*"))
            .find_iter(&code[..start])
            .last()
    {
        timeouts.extend(request_timeouts(code, binding.end()));
    }
    timeouts.sort_unstable();
    timeouts.dedup();
    timeouts
}

/// Whether an argument list holds more than one argument.
fn has_two_arguments(args: &str) -> bool {
    let args = args.trim_end();
    let args = args.strip_suffix(',').unwrap_or(args);
    let mut depth = 0usize;
    args.chars().any(|c| match c {
        '(' | '[' | '{' => {
            depth += 1;
            false
        }
        ')' | ']' | '}' => {
            depth = depth.saturating_sub(1);
            false
        }
        ',' => depth == 0,
        _ => false,
    })
}

/// The calls that put a body on a request.
const BODY_NEEDLES: &[&str] = &[
    ".body(",
    ".multipart(",
    "wrap_stream(",
    "Body::from(",
    "Body::wrap(",
];

/// Whether the body constructor at `at` is taken by a request whose
/// `.body(` or `.multipart(` call is checked in its place: a body bound
/// by its own `let <name> = …;` that a later `.body(<name>)` or
/// `.multipart(<name>)` puts on a request, or the argument of a
/// multipart `Part::stream(` in a function that sends a `.multipart(`.
fn body_taken_by_a_request(code: &str, at: usize, needle: &str) -> bool {
    use crate::test_helpers::test_sources::cached_regex;
    if needle == ".body(" || needle == ".multipart(" {
        return false;
    }
    if code.contains(".multipart(") && in_a_multipart_part(code, at) {
        return true;
    }
    let (start, end) = request_chain(code, at);
    let statement = code[start..end].trim_start();
    if !statement.starts_with("let ") {
        return false;
    }
    let (Some(name), _) = statement_binding(statement) else {
        return false;
    };
    cached_regex(format!(r"\.(?:body|multipart)\(\s*{name}\s*\)")).is_match(&code[end..])
}

/// Whether the call at `at` is an argument of `Part::stream(` or
/// `Part::stream_with_length(`.
fn in_a_multipart_part(code: &str, at: usize) -> bool {
    let mut depth = 0usize;
    for (i, c) in code[..at].char_indices().rev() {
        match c {
            ')' | ']' | '}' => depth += 1,
            '(' | '[' | '{' if depth > 0 => depth -= 1,
            '(' => {
                let before = &code[..i];
                return before.ends_with("Part::stream")
                    || before.ends_with("Part::stream_with_length");
            }
            '[' | '{' => return false,
            _ => {}
        }
    }
    false
}

/// A function that sends a request body (`.body(`, `.multipart(`,
/// `wrap_stream(`, `Body::from(`, `Body::wrap(`) sets the deadline its
/// client's [`TransferClient::deadline_for`] gives it, or is listed as
/// sending an API payload. Where the body came from does not matter, so
/// a sender handed its bytes or stream by a caller is held too. Each
/// request that sends a body (the chain of the statement that puts the
/// body on it, with the `let` that built the request it starts from)
/// carries a
/// `.timeout(` of its own, and every `.timeout(` on it takes
/// `<client>.deadline_for(len)` or a name last bound to one; a deadline
/// from [`UploadPolicy::deadline_for`], which names a request limit of
/// its own, a fixed time, a deadline computed and never set on the
/// request, or a timeout on another request does not count. Comments
/// are left out first.
fn upload_transfer(path: &str, body: &str) -> Transfer {
    let name = fn_name(body);
    let code = without_comments(body);
    if UPLOAD_PER_PART.contains(&(path, name.as_str()))
        && code.contains("deadline_for(")
        && code.contains("UPLOAD_PART_BYTES")
    {
        return Transfer::Bounded;
    }
    if !BODY_NEEDLES.iter().any(|needle| code.contains(needle)) {
        return Transfer::Unrelated;
    }
    if listed(API_SENDERS, path, &name) {
        return Transfer::Listed;
    }
    let each_request_bounded = BODY_NEEDLES
        .iter()
        .flat_map(|needle| code.match_indices(needle))
        .filter(|&(at, needle)| !body_taken_by_a_request(&code, at, needle))
        .all(|(at, _)| {
            let timeouts = request_timeouts(&code, at);
            !timeouts.is_empty()
                && timeouts.iter().all(|&at| {
                    let arg = call_args(&code[at..], ".timeout(")[0];
                    takes_client_deadline(&code, at, arg)
                })
        });
    if each_request_bounded
        && call_args(&code, "deadline_for(")
            .iter()
            .all(|args| !has_two_arguments(args))
    {
        Transfer::Bounded
    } else {
        Transfer::Unbounded
    }
}

/// A function that reads an HTTP answer's body as raw bytes
/// (`.bytes()`, `bytes_stream()`, `.chunk(`, `io::copy(`, `.read(&mut`,
/// `copy_to(`, `read_to_end(` beside a send or a ranged object read, or a
/// call of the byte-reading retry helper, which sends and reads in one
/// call) reads it through [`TransferClient::download`], or is listed as
/// reading an API document. A `.timeout(` beside a `.download(` is a
/// total on the blocking request and cuts the download, so it is
/// reported, and so is one in a function of the same source that the
/// downloading function calls to build its `RequestBuilder`.
fn download_transfer(path: &str, body: &str, siblings: &[String]) -> Transfer {
    const HELPER: &str = "retry_http_blocking_bytes";
    let name = fn_name(body);
    let body = &without_comments(body);
    if DOWNLOAD_PER_PART.contains(&(path, name.as_str())) {
        return Transfer::Bounded;
    }
    if body.contains(".download(") {
        let built_with_a_total = siblings.iter().any(|sibling| {
            let helper = fn_name(sibling);
            let signature = &sibling[..sibling.find('{').unwrap_or(sibling.len())];
            helper != name
                && signature.contains("RequestBuilder")
                && without_comments(sibling).contains(".timeout(")
                && body.match_indices(&format!("{helper}(")).any(|(at, _)| {
                    !body[..at]
                        .chars()
                        .next_back()
                        .is_some_and(|c| c.is_alphanumeric() || c == '_')
                })
        });
        return if body.contains(".timeout(") || built_with_a_total {
            Transfer::Unbounded
        } else {
            Transfer::Bounded
        };
    }
    let reads = [
        ".bytes()",
        "bytes_stream()",
        ".chunk(",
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
    classify: fn(&str, &str, &[String]) -> Transfer,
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
            match classify(&path, body, &source.bodies) {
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
    // builders cannot build; the connector reads the policy's fields,
    // restarts its read limit on every write, and caps each write so
    // Windows cannot take a whole body into the kernel at once.
    const OWN_CLIENT: &[(&str, &[&str])] = &[(
        "crates/stage-release/src/github/client.rs",
        &[
            "UPLOAD_POLICY",
            "set_connect_timeout(Some(policy.connect))",
            "set_read_timeout(Some(policy.answer))",
            "set_write_timeout(Some(policy.idle))",
            "set_reset_reader_on_write(true)",
            "CappedWrites(timeout)",
            "upload_connector(connector, &anodizer_core::http::UPLOAD_POLICY)",
        ],
    )];

    let uploads = hold_transfers(
        |path, body, _| upload_transfer(path, body),
        API_SENDERS,
        10,
        "a request that sends a body sets `.timeout(client.deadline_for(len))` on a client built by \
         `UPLOAD_POLICY`, or is listed in API_SENDERS with its reason",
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

    // Every client the policy builds takes a named limit, so the limit
    // the documentation states is the one the client runs with.
    let mut unnamed = Vec::new();
    for source in corpus {
        let path = relative(&source.path);
        for body in &source.bodies {
            for needle in ["blocking_builder(", "async_builder("] {
                for (at, _) in body.match_indices(needle) {
                    let args = body[at + needle.len()..].trim_start();
                    let args = args.strip_prefix("anodizer_core::http::").unwrap_or(args);
                    if !body[..at].ends_with("fn ")
                        && !args.starts_with("&self")
                        && !args.starts_with("request_limit::")
                    {
                        unnamed.push(format!("{path}: {}", fn_name(body)));
                    }
                }
            }
        }
    }
    assert!(
        unnamed.is_empty(),
        "a client the upload policy builds takes its limit from `http::request_limit`: {unnamed:#?}"
    );
    for (name, _) in REQUEST_LIMITS {
        let needle = format!("request_limit::{name}");
        assert!(
            corpus
                .iter()
                .any(|source| source.bodies.iter().any(|body| body.contains(&needle))),
            "`{needle}` is used by a production function"
        );
    }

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

/// Each reqwest client build in `code`, by offset, with whether it sets
/// a request limit. A `Client::new()` or `Client::default()` has none;
/// a `Client::builder()`, `ClientBuilder::new()` or
/// `ClientBuilder::default()` has one when its statement calls
/// `.timeout(` before its `.build()`. A builder whose statement never
/// calls `.build()` is handed on, and counts as having none, so a
/// builder kept in a variable or a struct field and built in a later
/// statement is reported: write such a build in one statement. A
/// `reqwest::get(` or `reqwest::blocking::get(`, with or without a
/// leading `::`, builds a client with no limit for its one request.
fn client_builds(code: &str) -> Vec<(usize, bool)> {
    let mut found: Vec<(usize, bool)> = ["reqwest::get(", "reqwest::blocking::get("]
        .iter()
        .flat_map(|needle| code.match_indices(needle))
        .filter(|(at, _)| {
            let before = &code[..*at];
            !before
                .strip_suffix("::")
                .unwrap_or(before)
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == ':')
        })
        .map(|(at, _)| (at, false))
        .collect();
    for needle in [
        "Client::new()",
        "Client::default()",
        "Client::builder()",
        "ClientBuilder::new()",
        "ClientBuilder::default()",
    ] {
        for (at, _) in code.match_indices(needle) {
            if code[..at]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_')
            {
                continue;
            }
            let builder =
                !needle.starts_with("Client::new") && !needle.starts_with("Client::default");
            let (_, end) = request_chain(code, at);
            let chain = &code[at..end.max(at)];
            let limited = builder
                && chain
                    .find(".build()")
                    .is_some_and(|build| chain[..build].contains(".timeout("));
            found.push((at, limited));
        }
    }
    found
}

/// Which reqwest module a path names: the crate root or `blocking`.
#[derive(Clone, Copy, PartialEq, Debug)]
enum ReqwestModule {
    Root,
    Blocking,
}

/// `path` read through the longest key of `known` that starts it: the
/// module the key names and the rest of the path, with a `blocking`
/// after the root folded into the module.
fn resolve_reqwest_path<'p>(
    path: &'p [String],
    known: &[(String, ReqwestModule)],
) -> Option<(ReqwestModule, &'p [String])> {
    let (key, module) = known
        .iter()
        .filter(|(key, _)| {
            let key: Vec<&str> = key.split("::").collect();
            key.len() <= path.len() && key.iter().zip(path).all(|(k, p)| k == p)
        })
        .max_by_key(|(key, _)| key.split("::").count())?;
    let rest = &path[key.split("::").count()..];
    match (module, rest.first()) {
        (ReqwestModule::Root, Some(next)) if next == "blocking" => {
            Some((ReqwestModule::Blocking, &rest[1..]))
        }
        _ => Some((*module, rest)),
    }
}

/// `path`, written in the module `module`, read from the crate root: a
/// path starting `crate` as written, one starting `self` under
/// `module`, each leading `super` one module up. Any other path starts
/// at a name in scope and is returned as written.
fn absolute(path: &[String], module: &[String]) -> Vec<String> {
    let mut base = module.to_vec();
    let rest = match path.first().map(String::as_str) {
        Some("self") => &path[1..],
        Some("super") => {
            let ups = path.iter().take_while(|p| *p == "super").count();
            base.truncate(base.len().saturating_sub(ups));
            &path[ups..]
        }
        _ => return path.to_vec(),
    };
    std::iter::once("crate".to_string())
        .chain(base)
        .chain(rest.iter().cloned())
        .collect()
}

/// The module the offset `at` of `code` sits in: `file_module` and the
/// name of each inline `mod <name> { … }` around it, outermost first.
fn module_at(code: &str, file_module: &[String], at: usize) -> Vec<String> {
    use crate::test_helpers::test_sources::cached_regex;
    let mut module = file_module.to_vec();
    for m in cached_regex(r"\bmod\s+(\w+)\s*\{".to_string()).captures_iter(code) {
        let open = m.get(0).map_or(0, |whole| whole.end() - 1);
        let mut depth = 0usize;
        let close = code[open..]
            .char_indices()
            .find_map(|(i, c)| {
                match c {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(open + i);
                        }
                    }
                    _ => {}
                }
                None
            })
            .unwrap_or(code.len());
        if open < at && at < close {
            module.push(m[1].to_string());
        }
    }
    module
}

/// The `use` statements of `code` that import a reqwest client or a
/// one-shot `get` under another name, by offset, and every name a
/// reqwest module is reached through in `code`, `code` being the module
/// `module` of its crate: `inherited` (the crate's `extern crate
/// reqwest as <r>` aliases and the modules other files of the crate
/// import, as `crate::<module>::<name>`), each `extern crate reqwest as
/// <r>` in `code`, each `use` of reqwest or of `reqwest::blocking`, with
/// or without `as`, and each `use` of a name already known (`use
/// reqwest as r; use r as q;`). A `use` path starting `self::` or
/// `super::` is read from the crate root ([`absolute`]), an inline
/// `mod <name> { … }` is a module of its own ([`module_at`]), and a
/// glob of a workspace module (`use super::*;`) brings in every name
/// known under it. Each name a `use` declares is known bare and as
/// `crate::<module>::<name>`.
///
/// An import is reported when it brings in `get` (`use reqwest::get`,
/// `use r::blocking::get as fetch`), a glob of either module
/// (`use reqwest::*`, `use reqwest::blocking::*`, which bring `get` in
/// with them), or `Client` / `ClientBuilder` under an `as` name.
fn reqwest_imports(
    code: &str,
    inherited: &[(String, ReqwestModule)],
    module: &[String],
) -> (Vec<usize>, Vec<(String, ReqwestModule)>) {
    let mut known: Vec<(String, ReqwestModule)> =
        vec![("reqwest".to_string(), ReqwestModule::Root)];
    known.extend(inherited.iter().cloned());
    known.extend(
        extern_crate_aliases(code)
            .into_iter()
            .map(|alias| (alias, ReqwestModule::Root)),
    );
    // (absolute path, `as` name, offset, the module the `use` sits in)
    type Use = (Vec<String>, Option<String>, usize, Vec<String>);
    let uses: Vec<Use> = use_paths(code)
        .into_iter()
        .map(|(path, alias, at)| {
            let scope = module_at(code, module, at);
            (absolute(&path, &scope), alias, at, scope)
        })
        .collect();
    let learn = |known: &mut Vec<(String, ReqwestModule)>, name: String, kind| {
        if name != "_" && !known.iter().any(|(key, _)| *key == name) {
            known.push((name, kind));
        }
    };
    let mut found = Vec::new();
    // A `use` may name an alias a later `use` of the file declares, so
    // the statements are read again until no new name appears.
    loop {
        let before = known.len();
        found.clear();
        for (path, alias, at, scope) in &uses {
            if path.last().is_some_and(|last| last == "*") {
                let parent = &path[..path.len() - 1];
                if resolve_reqwest_path(parent, &known).is_some_and(|(_, rest)| rest.is_empty()) {
                    found.push(*at);
                    continue;
                }
                let prefix = format!("{}::", parent.join("::"));
                let globbed: Vec<(String, ReqwestModule)> = known
                    .iter()
                    .filter_map(|(key, kind)| {
                        let name = key.strip_prefix(&prefix)?;
                        (!name.contains("::")).then(|| (name.to_string(), *kind))
                    })
                    .collect();
                for (name, kind) in globbed {
                    learn(&mut known, name, kind);
                }
                continue;
            }
            let Some((kind, rest)) = resolve_reqwest_path(path, &known) else {
                continue;
            };
            match rest {
                [] => {
                    let Some(name) = alias.clone().or_else(|| path.last().cloned()) else {
                        continue;
                    };
                    let exported = std::iter::once("crate".to_string())
                        .chain(scope.iter().cloned())
                        .chain(std::iter::once(name.clone()))
                        .collect::<Vec<_>>()
                        .join("::");
                    if name != "_" {
                        learn(&mut known, exported, kind);
                    }
                    learn(&mut known, name, kind);
                }
                [last] if last == "get" => found.push(*at),
                [.., last] if alias.is_some() && (last == "Client" || last == "ClientBuilder") => {
                    found.push(*at)
                }
                _ => {}
            }
        }
        if known.len() == before {
            break;
        }
    }
    (found, known)
}

/// Each name in `code` (the module `module` of its crate) a reqwest
/// client is reached through without being spelled `Client::…` or
/// `reqwest::get(`, by offset: an import [`reqwest_imports`] reports, a
/// `type <alias> = reqwest::…Client;` or `…ClientBuilder;`, and a
/// `<path>::get(` call whose path, read from the crate root
/// ([`absolute`]), names a reqwest module through a name
/// [`reqwest_imports`] knows (`r::get(`, `r::blocking::get(`,
/// `super::b::get(`, `crate::net::b::get(`). A path may start with
/// `::`. Comments are left out first, so a word in a comment inside a
/// `use` list is not an import.
///
/// The `use` names are read per file, which covers every function of
/// the file. The names other files of the crate reach a module by come
/// in through `inherited`: an `extern crate … as <r>` in the crate root
/// puts `<r>` in every module, and a module a file imports is reached
/// from another file as `crate::<module path>::<name>`, through as many
/// re-exports as [`alias_findings`] finds.
fn client_aliases(
    code: &str,
    inherited: &[(String, ReqwestModule)],
    module: &[String],
) -> Vec<usize> {
    use crate::test_helpers::test_sources::cached_regex;
    let code = &without_comments(code);
    let (mut found, known) = reqwest_imports(code, inherited, module);
    found.extend(
        cached_regex(
            r"\btype\s+\w+\s*=\s*(?:::)?reqwest::(?:\w+::)*(?:Client|ClientBuilder)\s*;"
                .to_string(),
        )
        .find_iter(code)
        .map(|found| found.start()),
    );
    for call in
        cached_regex(r"(?:^|[^\w:])((?:::\s*)?\w+(?:\s*::\s*\w+)*)\s*::\s*get\s*\(".to_string())
            .captures_iter(code)
    {
        let Some(path_match) = call.get(1) else {
            continue;
        };
        let path: Vec<String> = path_match
            .as_str()
            .split("::")
            .map(str::trim)
            .filter(|segment| !segment.is_empty())
            .map(str::to_string)
            .collect();
        // `reqwest::get(` itself is a client build `client_builds` reports.
        if path.first().is_some_and(|first| first == "reqwest") {
            continue;
        }
        let at = path_match.start();
        let path = absolute(&path, &module_at(code, module, at));
        if resolve_reqwest_path(&path, &known).is_some_and(|(_, rest)| rest.is_empty()) {
            found.push(at);
        }
    }
    found.sort_unstable();
    found.dedup();
    found
}

/// The `<r>` of each `extern crate reqwest as <r>` in `code`.
fn extern_crate_aliases(code: &str) -> Vec<String> {
    crate::test_helpers::test_sources::cached_regex(
        r"\bextern\s+crate\s+reqwest\s+as\s+(\w+)".to_string(),
    )
    .captures_iter(&without_comments(code))
    .filter_map(|c| c.get(1).map(|name| name.as_str().to_string()))
    .collect()
}

/// Every path a `use` in `code` imports, with its `as` name and the
/// offset of its `use`: the use tree flattened, so
/// `use a::{b::{self as c}, d}` gives `a::b` as `c` and `a::d`. A
/// `self` in a list names the path the list sits under, a leading
/// `self` is kept for [`absolute`], a glob ends its path in `*`, and a
/// leading `::` is dropped.
fn use_paths(code: &str) -> Vec<(Vec<String>, Option<String>, usize)> {
    fn tree(
        tokens: &[&str],
        at: &mut usize,
        mut prefix: Vec<String>,
        out: &mut Vec<(Vec<String>, Option<String>)>,
    ) {
        while let Some(&token) = tokens.get(*at) {
            *at += 1;
            match token {
                "::" => {}
                "{" => {
                    while tokens.get(*at).is_some_and(|t| *t != "}") {
                        tree(tokens, at, prefix.clone(), out);
                        if tokens.get(*at) == Some(&",") {
                            *at += 1;
                        }
                    }
                    *at += 1;
                    return;
                }
                "*" => {
                    prefix.push("*".to_string());
                    out.push((prefix, None));
                    return;
                }
                "," | "}" => {
                    *at -= 1;
                    out.push((prefix, None));
                    return;
                }
                name => {
                    // A `self` in a list names the path the list sits
                    // under; a leading one names the current module.
                    if name != "self" || prefix.is_empty() {
                        prefix.push(name.to_string());
                    }
                    match tokens.get(*at) {
                        Some(&"::") => {}
                        Some(&"as") => {
                            let alias = tokens.get(*at + 1).map(|a| a.to_string());
                            *at += 2;
                            out.push((prefix, alias));
                            return;
                        }
                        _ => {
                            out.push((prefix, None));
                            return;
                        }
                    }
                }
            }
        }
    }
    let word = crate::test_helpers::test_sources::cached_regex(r"::|[{},*]|\w+".to_string());
    let mut out = Vec::new();
    for statement in
        crate::test_helpers::test_sources::cached_regex(r"\buse\s+([^;]*);".to_string())
            .captures_iter(code)
    {
        let tokens: Vec<&str> = word.find_iter(&statement[1]).map(|t| t.as_str()).collect();
        let mut paths = Vec::new();
        tree(&tokens, &mut 0, Vec::new(), &mut paths);
        let at = statement.get(0).map_or(0, |m| m.start());
        out.extend(paths.into_iter().map(|(path, alias)| (path, alias, at)));
    }
    out
}

/// The module path of the source at `path` within its crate:
/// `src/lib.rs` and `src/main.rs` are the root, `src/net.rs` and
/// `src/net/mod.rs` are `net`.
fn module_path(path: &str) -> Vec<String> {
    let Some((_, inner)) = path.split_once("/src/") else {
        return Vec::new();
    };
    let mut parts: Vec<String> = inner
        .trim_end_matches(".rs")
        .split('/')
        .map(str::to_string)
        .collect();
    if matches!(
        parts.last().map(String::as_str),
        Some("mod" | "lib" | "main")
    ) {
        parts.pop();
    }
    parts
}

/// The `client_aliases` findings of `sources` (path, production text),
/// with each crate root's `extern crate reqwest as <r>` and each
/// reqwest module a file of the crate imports (as
/// `crate::<module path>::<name>`) applied to every file of the crate
/// (`crates/<name>/`).
fn alias_findings(sources: &[(String, &str)]) -> Vec<String> {
    let crate_of =
        |path: &str| -> String { path.splitn(3, '/').take(2).collect::<Vec<_>>().join("/") };
    let mut roots: std::collections::HashMap<String, Vec<(String, ReqwestModule)>> =
        std::collections::HashMap::new();
    for (path, text) in sources {
        if path.ends_with("/src/lib.rs") || path.ends_with("/src/main.rs") {
            roots.entry(crate_of(path)).or_default().extend(
                extern_crate_aliases(text)
                    .into_iter()
                    .map(|alias| (alias, ReqwestModule::Root)),
            );
        }
    }
    // A name one file imports from another's import (`pub use
    // crate::a::r as q;`) is known only once the other file's is, so the
    // files are read again until no new name appears.
    let mut exported: std::collections::HashMap<String, Vec<(String, ReqwestModule)>> =
        std::collections::HashMap::new();
    loop {
        let mut learned = false;
        for (path, text) in sources {
            let krate = crate_of(path);
            let mut inherited = roots.get(&krate).cloned().unwrap_or_default();
            inherited.extend(exported.get(&krate).cloned().unwrap_or_default());
            let (_, known) =
                reqwest_imports(&without_comments(text), &inherited, &module_path(path));
            let names = exported.entry(krate).or_default();
            for (key, kind) in known {
                if key.starts_with("crate::") && !names.iter().any(|(k, _)| *k == key) {
                    names.push((key, kind));
                    learned = true;
                }
            }
        }
        if !learned {
            break;
        }
    }
    let mut findings = Vec::new();
    for (path, text) in sources {
        let krate = crate_of(path);
        let mut inherited = roots.get(&krate).cloned().unwrap_or_default();
        inherited.extend(exported.get(&krate).cloned().unwrap_or_default());
        for at in client_aliases(text, &inherited, &module_path(path)) {
            findings.push(format!("{path}: an alias of a reqwest client type at {at}"));
        }
    }
    findings
}

/// Every reqwest client in production has a request limit: it is built
/// by [`UploadPolicy::blocking_builder`] or
/// [`UploadPolicy::async_builder`], which set the named limit it is
/// given, or by a reqwest builder that sets a `.timeout(` of its own.
/// A client with no limit waits forever on a server that takes the
/// connection and never answers.
#[test]
fn every_production_reqwest_client_has_a_request_limit() {
    use crate::test_helpers::test_sources::production_corpus;

    // The two policy builders hand the reqwest builder to
    // `TransferBuilder::build`, which sets the limit.
    const POLICY_BUILDERS: &[(&str, &str)] = &[
        ("crates/core/src/http.rs", "blocking_builder"),
        ("crates/core/src/http.rs", "async_builder"),
    ];
    let mut unlimited = Vec::new();
    let mut limited = Vec::new();
    let mut policy = Vec::new();
    let mut alias_sources = Vec::new();
    for source in production_corpus() {
        let path = relative(&source.path);
        if path.contains("/test_helpers/") || path.starts_with("crates/xtask/") {
            continue;
        }
        alias_sources.push((path.clone(), source.text.as_str()));
        for code in source.bodies.iter().chain(&source.items) {
            let name = fn_name(code);
            let code = without_comments(code);
            for (_, has_limit) in client_builds(&code) {
                let found = format!("{path}: {name}");
                if POLICY_BUILDERS.contains(&(path.as_str(), name.as_str())) {
                    policy.push(found);
                } else if has_limit {
                    limited.push(found);
                } else {
                    unlimited.push(found);
                }
            }
        }
    }
    unlimited.extend(alias_findings(&alias_sources));
    assert!(
        unlimited.is_empty(),
        "a reqwest client is built by `UPLOAD_POLICY.blocking_builder` or `async_builder` with \
         a `request_limit::` const, or sets a `.timeout(` before its `.build()`: {unlimited:#?}"
    );
    assert_eq!(policy.len(), POLICY_BUILDERS.len(), "{policy:#?}");
    assert_eq!(limited.len(), 11, "{limited:#?}");
}

#[test]
fn the_client_scan_reports_a_client_with_no_request_limit() {
    for code in [
        "fn f() {\n    let client = reqwest::Client::new();\n}",
        "fn f() {\n    let client = reqwest::blocking::Client::default();\n}",
        "fn f() {\n    let client = Client::new();\n}",
        "fn f() {\n    let client = reqwest::Client::builder().user_agent(UA).build()?;\n}",
        "fn f() {\n    let client = reqwest::ClientBuilder::new().build()?;\n}",
        "fn f() -> ClientBuilder {\n    reqwest::blocking::Client::builder().timeout(LIMIT)\n}",
        "fn f() {\n    let client = reqwest::Client::builder().build()?.timeout(LIMIT);\n}",
        "async fn f() {\n    let r = reqwest::get(url).await?;\n}",
        "fn f() {\n    let r = reqwest::blocking::get(url)?;\n}",
        "use reqwest::Client as Http;\nfn f() {\n    let client = Http::new();\n}",
        "use reqwest::{header, blocking::ClientBuilder as B};\nfn f() {\n    let client = B::new().build()?;\n}",
        "use ::reqwest::Client as C;\nfn f() {\n    let client = C::new();\n}",
        "type Http = reqwest::Client;\nfn f() {\n    let client = Http::new();\n}",
        "type Http = ::reqwest::blocking::ClientBuilder;\nfn f() {\n    let client = Http::new().build()?;\n}",
        "use reqwest::get;\nasync fn f() {\n    let r = get(url).await?;\n}",
        "use ::reqwest::blocking::get;\nfn f() {\n    let r = get(url)?;\n}",
        "use reqwest::blocking;\nfn f() {\n    let r = blocking::get(url)?;\n}",
        "use reqwest::{header, blocking};\nfn f() {\n    let r = blocking::get(url)?;\n}",
        "async fn f() {\n    let r = ::reqwest::get(url).await?;\n}",
        "use reqwest::blocking as b;\nfn f() {\n    let r = b::get(url)?;\n}",
        "use reqwest as r;\nasync fn f() {\n    let x = r::get(url).await?;\n}",
        "extern crate reqwest as r;\nasync fn f() {\n    let x = r::get(url).await?;\n}",
        "use reqwest as r;\nfn f() {\n    let x = r::blocking::get(url)?;\n}",
        "extern crate reqwest as r;\nfn f() {\n    let client = r::Client::new();\n}",
        "use reqwest::blocking::{self};\nfn f() {\n    let r = blocking::get(url)?;\n}",
        "use reqwest::{blocking::{self, Client}};\nfn f() {\n    let r = blocking::get(url)?;\n}",
        "use reqwest::{\n    // the header type\n    blocking,\n};\nfn f() {\n    let r = blocking::get(url)?;\n}",
        "use reqwest::{self as r};\nasync fn f() {\n    let x = r::get(url).await?;\n}",
        "use reqwest::{self as r, header};\nasync fn f() {\n    let x = r::get(url).await?;\n}",
        "use reqwest::{header::{self, HeaderMap}, self as r};\nasync fn f() {\n    let x = r::get(url).await?;\n}",
        "use reqwest::blocking::{self as b};\nfn f() {\n    let r = b::get(url)?;\n}",
        "use reqwest::{blocking::{self as b}};\nfn f() {\n    let r = b::get(url)?;\n}",
        "use reqwest::blocking::{Client, self as b};\nfn f() {\n    let r = b::get(url)?;\n}",
        "use reqwest::blocking::*;\nfn f() {\n    let r = get(url)?;\n}",
        "use reqwest::*;\nasync fn f() {\n    let r = get(url).await?;\n}",
        "use reqwest::{header, blocking::*};\nfn f() {\n    let r = get(url)?;\n}",
        "use reqwest as r;\nuse r::blocking as b;\nfn f() {\n    let x = b::get(url)?;\n}",
        "use r::blocking as b;\nuse reqwest as r;\nfn f() {\n    let x = b::get(url)?;\n}",
        "use reqwest as r;\nuse r as q;\nasync fn f() {\n    let x = q::get(url).await?;\n}",
        "use reqwest as r;\nuse r::blocking::*;\nfn f() {\n    let x = get(url)?;\n}",
        "use reqwest as r;\nuse r::get as fetch;\nasync fn f() {\n    let x = fetch(url).await?;\n}",
        "use reqwest as r;\nuse r::Client as C;\nfn f() {\n    let c = C::new();\n}",
    ] {
        assert_eq!(
            client_builds(code)
                .iter()
                .filter(|(_, limited)| !limited)
                .count()
                + client_aliases(code, &[], &[]).len(),
            1,
            "{code}"
        );
    }
    for code in [
        "fn f() {\n    let client = reqwest::blocking::Client::builder()\n        .user_agent(UA)\n        .timeout(LIMIT)\n        .build()?;\n}",
        "fn f() {\n    Ok(reqwest::Client::builder().timeout(LIMIT).build()?)\n}",
        "fn f() {\n    let client = match reqwest::blocking::Client::builder().timeout(LIMIT).build() {\n        Ok(c) => c,\n        Err(e) => return Err(e),\n    };\n}",
        "fn f() {\n    let client = UPLOAD_POLICY.async_builder(request_limit::MILESTONES).build()?;\n}",
        "fn f() {\n    let mock = MockGitHubClient::new();\n}",
        "use reqwest::Client;\nfn f() {\n    let client = Client::builder().timeout(LIMIT).build()?;\n}",
        "use reqwest::{Client, ClientBuilder};\nfn f() {\n    let r = cache::get(url);\n}",
        "fn f() {\n    let r = octocrab::instance().get(url, None::<&()>);\n}",
        "type Res<T> = reqwest::Result<T>;\nuse reqwest::header;\nfn f() {\n    let v = map.get(key);\n}",
        "use reqwest::blocking::Client;\nfn f() {\n    let r = cache::blocking::get(url);\n}",
        "use reqwest::blocking;\nfn f() {\n    let r = reqwest::blocking::Client::builder().timeout(LIMIT).build()?;\n}",
        "use reqwest::blocking as b;\nfn f() {\n    let r = cache::b::get(url);\n}",
        "use reqwest::blocking as b;\nfn f() {\n    let client = b::Client::builder().timeout(LIMIT).build()?;\n}",
        "use reqwest as r;\nfn f() {\n    let client = r::Client::builder().timeout(LIMIT).build()?;\n}",
        "extern crate reqwest as r;\nfn f() {\n    let v = cache::r::get(key);\n}",
        "use reqwest::{blocking::Client, header};\nfn f() {\n    let r = blocking::get(url);\n}",
        "use reqwest::blocking::{Client};\nfn f() {\n    let r = blocking::get(url);\n}",
        "use reqwest::{\n    // get the header type\n    header,\n};\nfn f() {\n    let v = map.get(key);\n}",
        "use reqwest::{header::{self as h}};\nfn f() {\n    let v = h::get(key);\n}",
        "use reqwest::{self as r};\nfn f() {\n    let v = cache::r::get(key);\n}",
        "use reqwest::{self};\nfn f() {\n    let v = r::get(key);\n}",
        "use reqwest::header::*;\nfn f() {\n    let v = map.get(key);\n}",
        "use cache as r;\nuse r::blocking as b;\nfn f() {\n    let v = b::get(key);\n}",
        "use std::collections::*;\nfn f() {\n    let v = get(key);\n}",
        "use reqwest as r;\nuse r::header;\nfn f() {\n    let v = header::get(key);\n}",
    ] {
        assert!(
            client_builds(code).iter().all(|(_, limited)| *limited)
                && client_aliases(code, &[], &[]).is_empty(),
            "{code}"
        );
    }
    let call = "async fn f() {\n    let v = r::get(url).await?;\n}";
    let sources = [
        (
            "crates/x/src/lib.rs".to_string(),
            "extern crate reqwest as r;\nmod a;",
        ),
        ("crates/x/src/a.rs".to_string(), call),
        ("crates/y/src/b.rs".to_string(), call),
    ];
    let findings = alias_findings(&sources);
    assert_eq!(findings.len(), 1, "{findings:#?}");
    assert!(
        findings[0].starts_with("crates/x/src/a.rs:"),
        "the crate root's extern crate alias reaches its other files only: {findings:#?}"
    );
    let reexported = [
        (
            "crates/x/src/lib.rs".to_string(),
            "pub use reqwest as r;\nmod a;\nmod net;",
        ),
        (
            "crates/x/src/net/mod.rs".to_string(),
            "pub use reqwest::blocking as b;",
        ),
        (
            "crates/x/src/a.rs".to_string(),
            "async fn f() {\n    let v = crate::r::get(url).await?;\n    let w = crate::net::b::get(url)?;\n}",
        ),
        (
            "crates/x/src/c.rs".to_string(),
            "use crate::net::b as fetch;\nfn f() {\n    let v = fetch::get(url)?;\n}",
        ),
        (
            "crates/y/src/d.rs".to_string(),
            "async fn f() {\n    let v = crate::r::get(url).await?;\n    let w = crate::net::b::get(url)?;\n}",
        ),
    ];
    let findings = alias_findings(&reexported);
    let files: Vec<&str> = findings
        .iter()
        .map(|f| f.split_once(':').map_or("", |(file, _)| file))
        .collect();
    assert_eq!(
        files,
        [
            "crates/x/src/a.rs",
            "crates/x/src/a.rs",
            "crates/x/src/c.rs"
        ],
        "a module another file of the crate imports is reached as crate::<path>::<name>: \
         {findings:#?}"
    );
}

#[test]
fn a_reqwest_module_reached_through_super_self_a_glob_or_two_reexports_is_reported() {
    let file = |path: &str, text: &'static str| (path.to_string(), text);
    let shapes: Vec<Vec<(String, &str)>> = vec![
        vec![
            file("crates/x/src/lib.rs", "mod net;"),
            file(
                "crates/x/src/net/mod.rs",
                "pub use reqwest::blocking as b;\nmod fetch;",
            ),
            file(
                "crates/x/src/net/fetch.rs",
                "fn f() {\n    let v = super::b::get(url)?;\n}",
            ),
        ],
        vec![
            file("crates/x/src/lib.rs", "mod net;"),
            file("crates/x/src/net.rs", "use reqwest as r;\nmod sub;"),
            file(
                "crates/x/src/net/sub.rs",
                "use super::*;\nfn f() {\n    let v = r::blocking::get(u)?;\n}",
            ),
        ],
        vec![
            file("crates/x/src/lib.rs", "mod net;"),
            file(
                "crates/x/src/net.rs",
                "pub(crate) use reqwest as r;\nmod sub;",
            ),
            file(
                "crates/x/src/net/sub.rs",
                "use super::r;\nfn f() {\n    let v = r::blocking::get(u)?;\n}",
            ),
        ],
        vec![
            file("crates/x/src/lib.rs", "mod a;\nmod b;\nmod c;"),
            file("crates/x/src/a.rs", "pub use reqwest as r;"),
            file("crates/x/src/b.rs", "pub use crate::a::r as q;"),
            file(
                "crates/x/src/c.rs",
                "fn f() {\n    let v = crate::b::q::blocking::get(u)?;\n}",
            ),
        ],
        vec![file(
            "crates/x/src/lib.rs",
            "mod inner {\n    pub use reqwest as r;\n}\nuse self::inner::r as q;\nfn f() {\n    let v = q::blocking::get(u)?;\n}",
        )],
    ];
    for sources in &shapes {
        let findings = alias_findings(sources);
        assert_eq!(findings.len(), 1, "{sources:#?}: {findings:#?}");
    }
    let clean: Vec<(String, &str)> = vec![
        file("crates/x/src/lib.rs", "mod net;\nmod other;"),
        file("crates/x/src/net.rs", "use cache as r;\nmod sub;"),
        file(
            "crates/x/src/net/sub.rs",
            "use super::*;\nfn f() {\n    let v = r::blocking::get(u)?;\n    let w = super::r::get(u);\n}",
        ),
        file(
            "crates/x/src/other.rs",
            "use super::net::*;\nfn f() {\n    let v = map.get(key);\n    let w = self::cache::get(k);\n}",
        ),
    ];
    let findings = alias_findings(&clean);
    assert!(findings.is_empty(), "{findings:#?}");
    let to = |p: &[&str]| p.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(
        absolute(&to(&["super", "super", "b"]), &to(&["net", "sub"])),
        to(&["crate", "b"])
    );
    assert_eq!(
        absolute(&to(&["self", "inner", "r"]), &to(&["net"])),
        to(&["crate", "net", "inner", "r"])
    );
    assert_eq!(
        absolute(&to(&["r", "blocking"]), &to(&["net"])),
        to(&["r", "blocking"])
    );
}

#[test]
fn every_whole_file_download_takes_its_deadline_from_the_upload_policy() {
    hold_transfers(
        download_transfer,
        API_READERS,
        5,
        "a whole-file download goes through `TransferClient::download`, or is listed in \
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
        let bounded = body.replace(".send()", ".timeout(client.deadline_for(len)).send()");
        assert_eq!(
            upload_transfer(path, &bounded),
            Transfer::Bounded,
            "{bounded}"
        );
        let wrapped = body.replace(
            ".send()",
            ".timeout(client.deadline_for(\n        data.len() as u64,\n    ))\n    .send()",
        );
        assert_eq!(
            upload_transfer(path, &wrapped),
            Transfer::Bounded,
            "{wrapped}"
        );
        let own_limit = body.replace(
            ".send()",
            ".timeout(UPLOAD_POLICY.deadline_for(f(len, 1), LIMIT)).send()",
        );
        assert_eq!(
            upload_transfer(path, &own_limit),
            Transfer::Unbounded,
            "a deadline that names its own request limit: {own_limit}"
        );
        let bound = body
            .replace(
                "{\n",
                "{\n    let send_deadline = client.deadline_for(len as u64);\n",
            )
            .replace(".send()", ".timeout(send_deadline).send()");
        assert_eq!(upload_transfer(path, &bound), Transfer::Bounded, "{bound}");
        for unbounded in [
            body.replace("{\n", "{\n    let d = client.deadline_for(len);\n")
                .replace(".send()", ".timeout(Duration::from_secs(5)).send()"),
            body.replace("{\n", "{\n    log(client.deadline_for(len));\n"),
            body.replace(
                ".send()",
                ".timeout(client.deadline_for(len).min(Duration::from_secs(5))).send()",
            ),
            body.replace("{\n", "{\n    let d = Duration::from_secs(5);\n")
                .replace(
                    ".send()",
                    ".timeout(d).timeout(client.deadline_for(len)).send()",
                ),
        ] {
            assert_eq!(
                upload_transfer(path, &unbounded),
                Transfer::Unbounded,
                "a timeout other than the client's deadline: {unbounded}"
            );
        }
    }
    for unbounded in [
        "fn send() {\n    client.put(url).timeout(client.deadline_for(len)).body(data.clone()).send();\n    client.put(other).body(data).send();\n}",
        "fn send() {\n    client.get(probe).timeout(client.deadline_for(0)).send();\n    client.put(url).body(data).send();\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    let d = Duration::from_secs(5);\n    client.put(url).timeout(d).body(data).send();\n}",
        "fn send() {\n    // let d = client.deadline_for(len);\n    client.put(url).timeout(d).body(data).send();\n}",
        "fn send() {\n    /* let d = client.deadline_for(len); */\n    client.put(url).timeout(d).body(data).send();\n}",
        "fn send() {\n    client.put(url).timeout(deadline_for(len)).body(data).send();\n}",
        "fn send() {\n    client.put(url).body(data).send(); // .timeout(client.deadline_for(len))\n}",
        "fn send() {\n    let probe = client.head(u).timeout(client.deadline_for(0));\n    client.put(url).body(data).send();\n}",
        "fn send() {\n    let req = client.put(url).body(data);\n    client.get(p).timeout(client.deadline_for(0)).send();\n    req.send();\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    if let Some(d) = other {\n        client.put(url).timeout(d).body(data).send();\n    }\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    for d in ds {\n        client.put(url).timeout(d).body(data).send();\n    }\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    retry(|d| client.put(url).timeout(d).body(data).send());\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    match other {\n        Some(d) => client.put(url).timeout(d).body(data).send(),\n        None => None,\n    }\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    while let Some(d) = next() {\n        client.put(url).timeout(d).body(data).send();\n    }\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    match other {\n        Some(\n            d,\n        ) => client.put(url).timeout(d).body(data).send(),\n        None => None,\n    }\n}",
        "fn send() {\n    let req = client.put(url).timeout(client.deadline_for(len)).body(data);\n    req.timeout(Duration::from_secs(5)).send();\n}",
        "fn send() {\n    let req = client.put(url).timeout(client.deadline_for(len)).body(data);\n    let again = req.try_clone().unwrap();\n    again.timeout(Duration::from_secs(1)).send();\n    req.send();\n}",
        "fn send() {\n    let mut req = client.put(url).timeout(client.deadline_for(len));\n    req = req.timeout(Duration::from_secs(5));\n    req.body(data).send();\n}",
        "fn send() {\n    let body = reqwest::Body::from(bytes);\n    client.put(url).body(body).send();\n}",
        "fn send() {\n    let body = Body::wrap_stream(stream);\n    client.put(url).timeout(Duration::from_secs(5)).body(body).send();\n}",
        "fn send() {\n    let req = client.put(url).timeout(client.deadline_for(len)).body(data);\n    let r2 = req;\n    r2.timeout(Duration::from_secs(5)).send();\n}",
        "fn send() {\n    let req = client.put(url).timeout(client.deadline_for(len)).body(data);\n    let r2 = req.header(\"a\", \"b\");\n    r2.timeout(Duration::from_secs(5)).send();\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    match x { A | B => {} }\n    retry(|d| client.put(url).timeout(d).body(data).send());\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    let m = a | b;\n    retry(|d| client.put(url).timeout(d).body(data).send());\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    let s = S { f: |d| client.put(url).timeout(d).body(data).send() };\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    let f = match x { A => |d| client.put(url).timeout(d).body(data).send(), };\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    retry(async |d| client.put(url).timeout(d).body(data).send().await);\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    let fs = [|d| client.put(url).timeout(d).body(data).send()];\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    let fs = vec![|d| client.put(url).timeout(d).body(data).send()];\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    retry(|_| |d| client.put(url).timeout(d).body(data).send());\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    retry(|| |d| client.put(url).timeout(d).body(data).send());\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    let f = loop { break |d| client.put(url).timeout(d).body(data).send(); };\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    let f = 'a: loop { break 'a |d| client.put(url).timeout(d).body(data).send(); };\n}",
    ] {
        assert_eq!(
            upload_transfer(path, unbounded),
            Transfer::Unbounded,
            "a request that sends a body without its own client deadline: {unbounded}"
        );
    }
    for bounded in [
        // cloudsmith's shape: a JSON POST, then the file with the deadline
        "fn stage() {\n    let slot = client.post(create).json(&meta).send()?;\n    client.post(slot.url).timeout(client.deadline_for(len)).multipart(form).send()?;\n}",
        "fn send() {\n    let d = Duration::from_secs(5);\n    let d = client.deadline_for(len);\n    client.put(\"http://h/x\").timeout(d).body(data).send();\n}",
        "fn send() {\n    let req = client.put(url).timeout(self.client.deadline_for(len));\n    req.body(data).send()\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    retry(|| client.put(url).timeout(d).body(reqwest::Body::from(data.clone())).send());\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    let resp = match client.put(url).timeout(d).body(data).send() {\n        Ok(r) => r,\n        Err(e) => return Err(e),\n    };\n}",
        "fn send() {\n    let body = reqwest::Body::from(bytes);\n    client.put(url).timeout(client.deadline_for(len)).body(body).send();\n}",
        "fn send() {\n    let body = Body::wrap_stream(stream);\n    client.put(url).timeout(client.deadline_for(len)).body(body).send();\n}",
        "fn send() {\n    let req = client.put(url).timeout(client.deadline_for(len)).body(data);\n    req.try_clone().unwrap().send();\n    req.send();\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    xs.iter().for_each(|d| log(d));\n    client.put(url).timeout(d).body(data).send();\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    match x {\n        Some(v) if v > d => client.put(url).timeout(d).body(data).send(),\n        _ => None,\n    }\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    if let Some(d) = other {\n        log(d);\n    }\n    client.put(url).timeout(d).body(data).send();\n}",
        "fn send() {\n    client.post(url).timeout(client.deadline_for(len)).multipart(Form::new().part(\"f\", Part::stream(Body::from(b)))).send();\n}",
        "fn send() {\n    let part = Part::stream(Body::from(bytes));\n    let form = Form::new().part(\"f\", part);\n    client.post(url).timeout(client.deadline_for(len)).multipart(form).send();\n}",
        "fn send() {\n    let mut req = client.put(url).timeout(client.deadline_for(len)).body(data);\n    req.try_clone().unwrap().send();\n    req = other.get(url2);\n    req.timeout(Duration::from_secs(5)).send();\n}",
        "fn send() {\n    let req = client.put(url).timeout(client.deadline_for(len)).body(data);\n    let resp = req.send()?;\n    let resp = resp.timeout(Duration::from_secs(5));\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    let ok = a && b || c;\n    client.put(url).timeout(d).body(data).send();\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    let ok = (a || b) && (c || d2);\n    client.put(url).timeout(d).body(data).send();\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    retry(|| client.put(url).timeout(d).body(data).send());\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    let m = |x| x | 1;\n    client.put(url).timeout(d).body(data).send();\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    let s = S { f: |x| x + 1 };\n    client.put(url).timeout(d).body(data).send();\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    match x { a::B | c::D => {} }\n    client.put(url).timeout(d).body(data).send();\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    let x: u8 = a | b | c;\n    client.put(url).timeout(d).body(data).send();\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    let ok = a > b || c;\n    client.put(url).timeout(d).body(data).send();\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    let y = x as W<u8> | d | 1;\n    client.put(url).timeout(d).body(data).send();\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    let y = match x { A::B => a | b, _ => 0 };\n    client.put(url).timeout(d).body(data).send();\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    let s = S { f: a | b | c };\n    client.put(url).timeout(d).body(data).send();\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    let fs = [|x| x | 1];\n    client.put(url).timeout(d).body(data).send();\n}",
        "fn send() {\n    let d = client.deadline_for(len);\n    retry(|_| |x| log(x));\n    client.put(url).timeout(d).body(data).send();\n}",
    ] {
        assert_eq!(
            upload_transfer(path, bounded),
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
        "fn fetch() {\n    let resp = client.get(u).send().await?;\n    resp.bytes_stream()\n}",
        "fn fetch() {\n    let mut resp = client.get(u).send().await?;\n    resp.chunk().await\n}",
        "fn fetch() {\n    let mut resp = client.get(u).send()?;\n    resp.copy_to(&mut out)\n}",
        "fn fetch() {\n    let mut resp = client.get(u).send()?;\n    resp.read_to_end(&mut buf)\n}",
    ] {
        assert_eq!(
            download_transfer(path, body, &[]),
            Transfer::Unbounded,
            "{body}"
        );
    }
    assert_eq!(
        download_transfer(
            path,
            "fn fetch() {\n    client.download(client.get(u))?.bytes()\n}",
            &[]
        ),
        Transfer::Bounded
    );
    for read in [
        ".bytes_stream()",
        ".chunk().await",
        ".copy_to(&mut out)",
        ".read_to_end(&mut buf)",
    ] {
        let body = format!(
            "fn fetch() {{\n    let mut d = client.download(client.get(u))?;\n    d{read}\n}}"
        );
        assert_eq!(
            download_transfer(path, &body, &[]),
            Transfer::Bounded,
            "{body}"
        );
    }
    for body in [
        "fn fetch() {\n    client.download(client.get(u).timeout(Duration::from_secs(5)))?.bytes()\n}",
        "fn fetch() {\n    let req = client.get(u).timeout(d);\n    client.download(req)?.bytes()\n}",
    ] {
        assert_eq!(
            download_transfer(path, body, &[]),
            Transfer::Unbounded,
            "a total on the download's request: {body}"
        );
    }
    let helper = "fn build_req(client: &Client, u: &str) -> reqwest::blocking::RequestBuilder {\n    client.get(u).timeout(Duration::from_secs(5))\n}".to_string();
    let plain = "fn build_req(client: &Client, u: &str) -> reqwest::blocking::RequestBuilder {\n    client.get(u).header(\"Accept\", \"*/*\")\n}".to_string();
    for body in [
        "fn fetch() {\n    client.download(build_req(client, u))?.bytes()\n}",
        "fn fetch() {\n    let req = build_req(client, u);\n    client.download(req)?.bytes()\n}",
    ] {
        assert_eq!(
            download_transfer(path, body, std::slice::from_ref(&helper)),
            Transfer::Unbounded,
            "a total on a request built by a helper: {body}"
        );
        assert_eq!(
            download_transfer(path, body, std::slice::from_ref(&plain)),
            Transfer::Bounded,
            "{body}"
        );
    }
    assert_eq!(
        download_transfer(
            "crates/stage-verify-release/src/registry.rs",
            "fn manifest_digest_with() {\n    retry_http_blocking_bytes_deadline(l, p, d, c, s, m)\n}",
            &[]
        ),
        Transfer::Listed
    );
    assert_eq!(
        download_transfer(
            path,
            "fn count() {\n    name.bytes().all(|b| b.is_ascii_digit())\n}",
            &[]
        ),
        Transfer::Unrelated
    );
}

/// Every page of a publisher that uploads whole files states the
/// policy's limits through the shared `transfer_limits` shortcode, and
/// the shortcode carries the policy's numbers.
#[test]
fn every_upload_page_states_the_policys_time_limits() {
    use crate::test_helpers::docs_pages::{
        docs_pages, other_site_pages, read_docs_page, repo_root,
    };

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

    // How long a dead peer goes unnoticed, for each operating system.
    for idle in IDLE_LIMITS {
        let clause = shortcode
            .split("; ")
            .find(|clause| clause.contains(&format!("on {}", idle.os)))
            .unwrap_or_else(|| panic!("transfer_limits.md has a clause for {}", idle.os));
        let minutes = idle.after(&policy).as_secs() / 60;
        assert!(
            clause.contains(&format!("about {minutes} minutes")),
            "transfer_limits.md says about {minutes} minutes for {}: {clause}",
            idle.os
        );
        if idle.probes > 1 {
            let probes = format!("{} unanswered keepalive probes", idle.probes);
            assert!(
                clause.contains(&probes),
                "transfer_limits.md says `{probes}` for {}",
                idle.os
            );
        }
    }

    // Each page with the API call limit of its publisher's client.
    const PAGES: &[(&str, &str)] = &[
        ("publish/artifactory.md", "ARTIFACTORY"),
        ("publish/chocolatey.md", "CHOCOLATEY"),
        ("publish/cloudsmith.md", "CLOUDSMITH"),
        ("publish/gemfury.md", "GEMFURY"),
        ("publish/iru.md", "IRU"),
        ("publish/pypi.md", "PYPI"),
        ("publish/scm/gitea.md", "GITEA"),
        ("publish/scm/gitlab.md", "GITLAB"),
        ("publish/upload.md", "ARTIFACTORY"),
    ];
    let limit_of = |name: &str| {
        REQUEST_LIMITS
            .iter()
            .find(|(entry, _)| *entry == name)
            .unwrap_or_else(|| panic!("{name} is in REQUEST_LIMITS"))
            .1
    };
    let calling: Vec<String> = docs_pages()
        .iter()
        .map(|page| page.to_string_lossy().into_owned())
        .filter(|page| read_docs_page(page).contains("transfer_limits("))
        .collect();
    let listed: Vec<String> = PAGES.iter().map(|(page, _)| page.to_string()).collect();
    assert_eq!(
        calling, listed,
        "every page that calls transfer_limits is in PAGES, with its publisher's limit"
    );
    for page in other_site_pages() {
        let text = std::fs::read_to_string(repo_root().join(&page)).expect("site page");
        assert!(
            !text.contains("transfer_limits("),
            "{} calls transfer_limits outside the docs pages PAGES reads",
            page.display()
        );
    }
    for (page, name) in PAGES {
        let text = read_docs_page(page);
        let call = format!(
            "{{{{ transfer_limits(api=\"{} seconds\"",
            limit_of(name).as_secs()
        );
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
    let rate_limit = format!(
        "waits at most {} seconds for GitHub to answer",
        limit_of("GITHUB_RATE_LIMIT").as_secs()
    );
    assert!(
        github.contains(&rate_limit),
        "github.md says `{rate_limit}`"
    );
    let milestones = read_docs_page("publish/milestones.md");
    let needle = format!(
        "waits at most {} seconds for the forge to answer",
        limit_of("MILESTONES").as_secs()
    );
    assert!(
        milestones.contains(&needle),
        "milestones.md says `{needle}`"
    );

    // object_store's request limit covers the 4 parts of 10 MiB a file
    // keeps in flight.
    let per_part = policy
        .deadline_for(4 * 10 * 1024 * 1024, limit_of("BLOB"))
        .as_secs();
    let blob = read_docs_page("publish/blob-storage.md");
    let needle = format!("{} minutes {} seconds", per_part / 60, per_part % 60);
    assert!(blob.contains(&needle), "blob-storage.md says `{needle}`");
}

/// A refused request prints the origin it went to and none of the
/// userinfo, path, query or fragment.
#[test]
fn a_failed_request_keeps_its_origin_and_drops_the_rest_of_the_url() {
    let _offline = crate::test_helpers::network_guard::offline_process_locked();
    let addr = crate::test_helpers::refusing_addr::refusing_addr();
    let url = format!("http://user:PASSWORD@{addr}/api/SECRETPATH?token=SECRETQUERY#FRAG");
    let err = reqwest::blocking::Client::new()
        .get(&url)
        .send()
        .expect_err("nothing listens on the refusing address");
    for printed in [
        format!("{:#}", redacted(err)),
        format!(
            "{:#}",
            anyhow::Error::new(crate::retry::HttpError::new(
                reqwest::blocking::Client::new()
                    .get(&url)
                    .send()
                    .expect_err("refused"),
                0
            ))
        ),
        format!(
            "{:#}",
            anyhow::Error::new(crate::retry::Retriable::new(
                reqwest::blocking::Client::new()
                    .get(&url)
                    .send()
                    .expect_err("refused"),
            ))
        ),
    ] {
        assert!(
            printed.starts_with(&format!("error sending request (http://{addr}): ")),
            "{printed}"
        );
        for secret in [
            "user",
            "PASSWORD",
            "/api",
            "SECRETPATH",
            "SECRETQUERY",
            "FRAG",
        ] {
            assert!(!printed.contains(secret), "{secret}: {printed}");
        }
    }
}

/// A mistyped API host is named in the error, so the typo can be found.
#[test]
fn a_host_that_does_not_resolve_is_named_in_the_error() {
    // A resolver that fails every name as the host's would, so the request
    // asks no DNS server and no proxy is handed the name.
    struct NoSuchHost;
    impl reqwest::dns::Resolve for NoSuchHost {
        fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
            let err = std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!(
                    "failed to lookup address information: {} not known",
                    name.as_str()
                ),
            );
            Box::pin(std::future::ready(Err(err.into())))
        }
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(20))
        .no_proxy()
        .dns_resolver(std::sync::Arc::new(NoSuchHost))
        .build()
        .unwrap();
    let err = client
        .get("https://gitea.example.invalid/api/v1/repos/o/r/releases?token=SECRET")
        .send()
        .expect_err("the resolver refuses every name");
    let printed = format!("{:#}", redacted(err));
    assert!(
        printed.starts_with("error sending request (https://gitea.example.invalid): "),
        "{printed}"
    );
    assert!(printed.contains("dns error"), "{printed}");
    assert!(
        printed.contains("gitea.example.invalid not known"),
        "{printed}"
    );
    assert!(!printed.contains("SECRET"), "{printed}");
    assert!(!printed.contains("/api/v1"), "{printed}");
}

/// A non-default port is part of the origin; a default one is not
/// written.
#[test]
fn the_origin_names_a_port_only_when_it_is_not_the_default() {
    let origin = |u: &str| url_origin(&reqwest::Url::parse(u).unwrap());
    assert_eq!(
        origin("https://h.example:8443/p?q=1"),
        "https://h.example:8443"
    );
    assert_eq!(origin("https://h.example:443/p"), "https://h.example");
    assert_eq!(origin("http://u:p@[::1]:8080/x"), "http://[::1]:8080");
}

/// A printed URL keeps scheme, host and path, and masks each part that
/// can hold a token.
/// A paging value stays readable, every other query value is masked, and
/// a URL a secret was rendered into prints its paging value no more than
/// the rest of it.
#[test]
fn a_paging_value_is_kept_only_where_nothing_secret_was_rendered() {
    assert_eq!(
        display_url("https://api.example/apps?page=2&per_page=50&limit=10&offset=0"),
        "https://api.example/apps?page=2&per_page=50&limit=10&offset=0"
    );
    assert_eq!(
        display_url("https://api.example/apps?page=two&token=x&cursor=abc"),
        "https://api.example/apps?page=<redacted>&token=<redacted>&cursor=<redacted>"
    );
    let secret = RenderedUrl::new("https://api.example/S3CRET/apps?page=2".into(), true);
    assert_eq!(secret.display(), "https://api.example");
}

/// Any read of an environment or custom variable marks a template, through
/// any filter or function, and a template reading none does not.
#[test]
fn a_template_reading_a_variable_through_any_filter_carries_a_secret() {
    for template in [
        "https://h/{{ .Env.GIST_ID }}/a",
        "https://h/{{ .Env.GIST_ID | urlencode }}/a",
        "https://h/{{ upper .Env.GIST_ID }}/a",
        "https://h/{{ b64enc .Env.GIST_ID }}/a",
        "https://h/{{ index .Env \"GIST_ID\" }}/a",
        "https://h/{{ envOrDefault \"GIST_ID\" \"x\" }}/a",
        "https://h/{{ .Var.gist }}/a",
    ] {
        assert!(
            crate::template::reads_a_variable_value(template),
            "{template}"
        );
    }
    for template in [
        "https://h/{{ .Version }}/a",
        "https://h/{{ .ProjectName | lower }}/Env/a",
        "https://h/Environment/a",
    ] {
        assert!(
            !crate::template::reads_a_variable_value(template),
            "{template}"
        );
    }
}

/// The include fetch (`${VAR}` expanded when the config loads) and a
/// rendered `from_url` (`{{ .Env.VAR }}`) print a URL the same way: as
/// written when it reads a variable, through `display_url` when it does
/// not.
#[test]
fn an_include_url_and_a_rendered_url_print_alike() {
    let vars = {
        let mut v = crate::template::TemplateVars::new();
        v.set_env("GIST_ID", "GISTSECRETid4242");
        v
    };
    let rendered = crate::template::render_url(
        "https://gist.example/me/{{ .Env.GIST_ID }}/raw/a.yaml?t=1",
        &vars,
    )
    .unwrap();
    assert_eq!(
        rendered.display(),
        "https://gist.example/me/{{ .Env.GIST_ID }}/raw/a.yaml?t=<redacted>"
    );
    assert_eq!(
        display_written_url("https://gist.example/me/${GIST_ID}/raw/a.yaml?t=1"),
        "https://gist.example/me/${GIST_ID}/raw/a.yaml?t=<redacted>"
    );
    let plain = "https://gist.example/me/abc/raw/a.yaml?t=1";
    let rendered_plain = crate::template::render_url(plain, &vars).unwrap();
    assert_eq!(rendered_plain.display(), display_url(plain));
    assert_eq!(display_written_url(plain), display_url(plain));
}

/// A URL that reads a variable prints each block that reads none expanded
/// and each block that reads one, or that does not render alone, as
/// written.
#[test]
fn a_secret_url_prints_its_variable_free_blocks_expanded() {
    let mut vars = crate::template::TemplateVars::new();
    vars.set("Version", "1.0.0");
    vars.set("ProjectName", "demo");
    vars.set_env("TOKEN", "SECRETtoken42");
    let rendered = crate::template::render_url(
        "https://h.example/{{ .ProjectName }}/{{ .Version }}/{{ .Env.TOKEN }}/\
         {% if true %}x{% endif %}/{{ .Var.who | default(value=\"a\") }}/a.tgz",
        &vars,
    )
    .unwrap();
    let shown = rendered.display();
    assert_eq!(
        shown,
        "https://h.example/demo/1.0.0/{{ .Env.TOKEN }}/\
         {% if true %}x{% endif %}/{{ .Var.who | default(value=\"a\") }}/a.tgz"
    );
    assert!(!shown.contains("SECRETtoken42"));
    assert!(rendered.carries_secret());
    assert!(rendered.as_str().contains("SECRETtoken42"));
}

/// A record keeps a secret URL as written, which holds no secret, and a later
/// run renders it back to the URL the release sent to; a URL that reads no
/// variable and an old record holding the rendered URL are sent as recorded.
#[test]
fn a_recorded_url_holds_no_secret_and_renders_back_to_the_url_sent() {
    let mut vars = crate::template::TemplateVars::new();
    vars.set("Version", "1.0.0");
    vars.set_env("ANODIZER_RECORD_PROBE_TOKEN", "SECRETtoken42");
    let template = "https://h.example/{{ .Version }}/{{ .Env.ANODIZER_RECORD_PROBE_TOKEN }}/?t={{ .Env.ANODIZER_RECORD_PROBE_TOKEN }}";
    let rendered = crate::template::render_url(template, &vars)
        .unwrap()
        .map(|u| u.replacen("/?", "/a.tgz?", 1));
    let recorded = rendered.recorded();
    assert_eq!(
        recorded,
        "https://h.example/1.0.0/{{ .Env.ANODIZER_RECORD_PROBE_TOKEN }}/a.tgz?t={{ .Env.ANODIZER_RECORD_PROBE_TOKEN }}"
    );
    assert_eq!(
        RenderedUrl::display_recorded(&recorded, true),
        "https://h.example/1.0.0/{{ .Env.ANODIZER_RECORD_PROBE_TOKEN }}/a.tgz?t=<redacted>"
    );
    let again = crate::template::render_recorded_url(&recorded, true, &vars).unwrap();
    assert_eq!(again.as_str(), rendered.as_str());
    assert_eq!(again.display(), rendered.display());

    let plain = crate::template::render_url("https://h.example/{{ .Version }}", &vars).unwrap();
    assert_eq!(plain.recorded(), "https://h.example/1.0.0");
    let old = "https://h.example/SECRETtoken42/a";
    let sent = crate::template::render_recorded_url(old, true, &vars).unwrap();
    assert_eq!(sent.as_str(), old);
    assert_eq!(sent.display(), "https://h.example");
    assert_eq!(
        RenderedUrl::display_recorded(old, true),
        "https://h.example"
    );

    let err = crate::template::render_recorded_url(
        &recorded,
        true,
        &crate::template::TemplateVars::new(),
    )
    .unwrap_err();
    let message = format!("{err:#}");
    assert_eq!(
        message,
        "render the recorded URL https://h.example/1.0.0/{{ .Env.ANODIZER_RECORD_PROBE_TOKEN }}/a.tgz?t=<redacted>: \
         ANODIZER_RECORD_PROBE_TOKEN not set in this run"
    );
}

/// A kept block that reads a secret and the crate's `Tag` is recorded with
/// the tag fixed, so a rollback that renders the record in the root scope
/// (another crate's tag) sends to the URL the crate's release sent to.
#[test]
fn a_recorded_block_reading_a_secret_and_the_tag_keeps_the_crates_tag() {
    let mut crate_vars = crate::template::TemplateVars::new();
    crate_vars.set("Tag", "app-v2.0.0");
    crate_vars.set("Version", "2.0.0");
    crate_vars.set_env("ANODIZER_RECORD_SCOPE_BUCKET", "SECRETbucket7");
    let template = "https://h.example/{{ printf \"%s/%s\" .Env.ANODIZER_RECORD_SCOPE_BUCKET .Tag }}/{{ Version }}";
    let rendered = crate::template::render_url(template, &crate_vars).unwrap();
    assert_eq!(
        rendered.as_str(),
        "https://h.example/SECRETbucket7/app-v2.0.0/2.0.0"
    );
    let recorded = rendered.recorded();
    assert_eq!(
        recorded,
        "https://h.example/{{ printf \"%s/%s\" .Env.ANODIZER_RECORD_SCOPE_BUCKET \"app-v2.0.0\" }}/2.0.0"
    );
    assert!(!recorded.contains("SECRETbucket7"));

    let mut root_vars = crate::template::TemplateVars::new();
    root_vars.set("Tag", "core-v1.0.0");
    root_vars.set("Version", "1.0.0");
    root_vars.set_env("ANODIZER_RECORD_SCOPE_BUCKET", "SECRETbucket7");
    let again = crate::template::render_recorded_url(&recorded, true, &root_vars).unwrap();
    assert_eq!(again.as_str(), rendered.as_str());

    // A field of another value named like a scoped variable, and the same
    // name inside a string literal, stay as written.
    crate_vars.set_env("Tag", "env-tag");
    let field = crate::template::render_url(
        "https://h.example/{{ .Env.Tag }}/{{ printf \"Tag-%s\" .Env.ANODIZER_RECORD_SCOPE_BUCKET }}",
        &crate_vars,
    )
    .unwrap();
    assert_eq!(
        field.recorded(),
        "https://h.example/{{ .Env.Tag }}/{{ printf \"Tag-%s\" .Env.ANODIZER_RECORD_SCOPE_BUCKET }}"
    );
}

/// A kept block holding non-ASCII text is recorded with that text as
/// written, and a string literal in it ends where the engine ends it: a
/// backslash before a quote escapes nothing, so a scoped variable after the
/// quote is code and is fixed to its value.
#[test]
fn a_recorded_block_keeps_non_ascii_text_and_ends_a_literal_where_the_engine_does() {
    let mut vars = crate::template::TemplateVars::new();
    vars.set("Tag", "app-v2.0.0");
    vars.set_env("ANODIZER_RECORD_UTF8_TOKEN", "SECRETutf8");
    let rendered = crate::template::render_url(
        "https://h.example/{{ printf \"%s-café-🚀-%s\" .Env.ANODIZER_RECORD_UTF8_TOKEN .Tag }}",
        &vars,
    )
    .unwrap();
    assert_eq!(
        rendered.recorded(),
        "https://h.example/{{ printf \"%s-café-🚀-%s\" .Env.ANODIZER_RECORD_UTF8_TOKEN \"app-v2.0.0\" }}"
    );

    // A backslash escapes nothing, so `"%s%s\"` closes at its second quote
    // and the `.Tag` after it is code.
    let backslash = crate::template::render_url(
        "https://h.example/{{ printf \"%s%s\\\" .Env.ANODIZER_RECORD_UTF8_TOKEN .Tag }}",
        &vars,
    )
    .unwrap();
    assert_eq!(
        backslash.recorded(),
        "https://h.example/{{ printf \"%s%s\\\" .Env.ANODIZER_RECORD_UTF8_TOKEN \"app-v2.0.0\" }}"
    );
}

/// A URL template that fails to render is quoted with a token written
/// literally into its userinfo or query masked, in the message and in the
/// engine's own source excerpt alike; a template that is not a URL is quoted
/// as written.
#[test]
fn a_failed_url_template_render_quotes_no_literal_credential() {
    let vars = crate::template::TemplateVars::new();
    let err = crate::template::render(
        "https://ci:LITERALPASS@h.example/{{ .Tag | nosuchfilter }}?t=LITERALQ",
        &vars,
    )
    .unwrap_err();
    let message = format!("{err:#}");
    assert!(!message.contains("LITERAL"), "{message}");
    assert!(
        message.contains("https://<redacted>@h.example/{{ .Tag | nosuchfilter }}?t=<redacted>"),
        "{message}"
    );
    assert!(
        message.contains("https://<redacted>@h.example/{{ Tag | nosuchfilter }}?t=<redacted>"),
        "{message}"
    );
    let err = crate::template::render("note ci:LIT {{ .Tag | nosuchfilter }}", &vars).unwrap_err();
    assert!(format!("{err:#}").contains("note ci:LIT {{ .Tag | nosuchfilter }}"));
}

#[test]
fn a_printed_url_masks_its_userinfo_query_values_and_fragment() {
    assert_eq!(
        display_url(
            "https://gitlab.example.com/api/v4/projects/1/repository/files/a.yaml/raw?ref=main&private_token=glpat-SECRET"
        ),
        "https://gitlab.example.com/api/v4/projects/1/repository/files/a.yaml/raw?ref=<redacted>&private_token=<redacted>"
    );
    assert_eq!(
        display_url("https://user:SECRET@host.example/config.yaml"),
        "https://<redacted>@host.example/config.yaml"
    );
    assert_eq!(display_url("https://h/x?SECRET"), "https://h/x?<redacted>");
    assert_eq!(display_url("https://h/x#SECRET"), "https://h/x#<redacted>");
    assert_eq!(display_url("https://h/x?"), "https://h/x?");
    assert_eq!(display_url("https://h/x.yaml"), "https://h/x.yaml");
    assert_eq!(display_url("https://h.example"), "https://h.example");
    assert_eq!(display_url("https://h.example/"), "https://h.example/");
    assert_eq!(
        display_url("https://h.example?k=v"),
        "https://h.example?k=<redacted>"
    );
    assert_eq!(display_url("not a url?k=SECRET"), UNPRINTABLE_URL);
}

/// A password holding `/`, `?`, `#` or a space ends the authority where
/// a hand split would cut it; the `url` crate reads the first three as
/// a bad port, so the value prints as unparseable, and the space is
/// encoded inside the userinfo, which is masked.
#[test]
fn a_password_holding_a_url_delimiter_is_never_printed() {
    for (url, shown) in [
        ("https://ci:SE/CRET@host.example/a.yaml", UNPRINTABLE_URL),
        ("https://ci:SE?CRET@host.example/a.yaml", UNPRINTABLE_URL),
        ("https://ci:SE#CRET@host.example/a.yaml", UNPRINTABLE_URL),
        (
            "https://ci:SE CRET@host.example/a.yaml",
            "https://<redacted>@host.example/a.yaml",
        ),
    ] {
        let printed = display_url(url);
        assert_eq!(printed, shown, "{url}");
        assert!(
            !printed.contains("SE") && !printed.contains("CRET"),
            "{url}: {printed}"
        );
    }
}

/// A credential URL prints its origin only, and nothing of a value that
/// does not parse or has no host.
#[test]
fn a_secret_url_prints_its_origin_only() {
    for (url, shown) in [
        (
            "https://hooks.slack.com/services/T0/B0/SECRET",
            "https://hooks.slack.com",
        ),
        (
            "https://u:SECRET@discord.com:8443/api/webhooks/1/SECRET?x=SECRET#SECRET",
            "https://discord.com:8443",
        ),
        ("ftp://hooks.example/SECRET", "ftp://hooks.example"),
        ("hooks.slack.com/services/T0/B0/SECRET", UNPRINTABLE_URL),
        ("https://ci:SECRET/x@host.example/SECRET", UNPRINTABLE_URL),
        ("mailto:SECRET@example.com", UNPRINTABLE_URL),
        ("", UNPRINTABLE_URL),
    ] {
        assert_eq!(display_secret_url(url), shown, "{url}");
    }
}

/// Every spelling of a rendered URL a library prints is replaced with its
/// display form: as rendered, without its trailing `/`, normalized by the
/// URL parser, percent-encoded whole, and its part after the origin; a URL
/// in no such spelling is cut to its origin when the render carries a
/// secret.
#[test]
fn a_rendered_url_in_any_spelling_is_printed_through_its_display_form() {
    let ep = RenderedUrl::rendered(
        "http://127.0.0.1:1/TOK EN/ep/?sig=TOK EN".into(),
        "http://127.0.0.1:1/{{ .Env.T }}/ep/?sig={{ .Env.T }}",
        true,
    );
    let written = "http://127.0.0.1:1/{{ .Env.T }}/ep/?sig=<redacted>";
    for (text, shown) in [
        (
            "PUT http://127.0.0.1:1/TOK EN/ep/?sig=TOK EN/b/k failed".to_string(),
            format!("PUT {written}/b/k failed"),
        ),
        (
            "PUT http://127.0.0.1:1/TOK EN/ep/?sig=TOK EN"
                .trim_end_matches('/')
                .to_string(),
            format!("PUT {written}"),
        ),
        (
            format!(
                "url ({}/b/k)",
                reqwest::Url::parse("http://127.0.0.1:1/TOK EN/ep/?sig=TOK EN").unwrap()
            ),
            format!("url ({written}/b/k)"),
        ),
        (
            format!(
                "?next={}",
                percent_encoding::utf8_percent_encode(
                    "http://127.0.0.1:1/TOK EN/ep/?sig=TOK EN",
                    percent_encoding::NON_ALPHANUMERIC
                )
            ),
            format!("?next={written}"),
        ),
        (
            "path /TOK EN/ep/?sig=TOK EN/b/k".to_string(),
            "path /{{ .Env.T }}/ep/?sig=<redacted>/b/k".to_string(),
        ),
        (
            "redirected to http://127.0.0.1:1/TOK%20EN/other?x=1".to_string(),
            "redirected to http://127.0.0.1:1".to_string(),
        ),
    ] {
        let redacted = redact_rendered(&text, &ep);
        assert_eq!(redacted, shown, "{text}");
        assert!(!redacted.contains("TOK"), "{redacted}");
    }
    let literal = RenderedUrl::new("https://s3.example/ep?sig=LIT".into(), false);
    assert_eq!(
        redact_rendered(
            "PUT https://s3.example/ep?sig=LIT/b/k; see https://docs.example/a?k=v",
            &literal
        ),
        "PUT https://s3.example/ep?sig=<redacted>/b/k; see https://docs.example/a?k=<redacted>"
    );
    assert_eq!(redact_rendered("no url here", &literal), "no url here");
}

/// A URL anywhere in a template's literal text is masked in the render
/// error, its scheme written literally or by a block, and the source
/// excerpt still points at the block that failed; a render for a URL field
/// masks the template whole, and a template holding no URL is quoted as
/// written.
#[test]
fn every_url_a_failed_render_quotes_is_masked_and_the_caret_keeps_its_block() {
    let vars = crate::template::TemplateVars::new();
    let message = |t: &str| format!("{:#}", crate::template::render(t, &vars).unwrap_err());
    let cases = [
        (
            "{{ .ProjectName }}https://u:LITPASS@h/x?token=LITTOK {{ .Version",
            "failed to parse template: {{ .ProjectName }}https://<redacted>@h/x?token=<redacted> {{ .Version: error: Found `.` but expected one of: integer, float, string, bool, ident, `-`, `not`, `<`, `{`, `[` or `(`\n --> __inline__:1:61\n  |\n1 | {{ ProjectName }}https://<redacted>@h/x?token=<redacted> {{ .Version\n  |                                                             ^\n",
        ),
        (
            "{{ .Env.SCHEME }}://u:LITPASS@h/{{ .Tag | nosuchfilter }}",
            "failed to parse template: {{ .Env.SCHEME }}://<redacted>@h/{{ .Tag | nosuchfilter }}: error: Unknown filter `nosuchfilter`\n --> __inline__:1:42\n  |\n1 | {{ Env.SCHEME }}://<redacted>@h/{{ Tag | nosuchfilter }}\n  |                                          ^^^^^^^^^^^^\n",
        ),
        (
            "{{ if .IsSnapshot }}https://u:LITPASS@h/{{ .Tag | nosuchfilter }}?t=LITTOK&page=2#LITFRAG{{ end }}",
            "failed to parse template: {{ if .IsSnapshot }}https://<redacted>@h/{{ .Tag | nosuchfilter }}?t=<redacted>&page=2#<redacted>{{ end }}: error: Unknown filter `nosuchfilter`\n --> __inline__:1:50\n  |\n1 | {% if IsSnapshot %}https://<redacted>@h/{{ Tag | nosuchfilter }}?t=<redacted>&page=2#<redacted>{% endif %}\n  |                                                  ^^^^^^^^^^^^\n",
        ),
    ];
    for (template, expected) in cases {
        assert_eq!(
            message(template).trim_end(),
            expected.trim_end(),
            "{template}"
        );
    }

    // Masking took away what failed (an unclosed block in a query value),
    // so the masked forms are put in place of the quoted ones.
    let shown = message("https://h/x?t=LITTOK{{ .Version");
    assert!(!shown.contains("LIT"), "{shown}");
    assert!(shown.contains("https://h/x?t=<redacted>"), "{shown}");

    // A render for a URL field reads the whole template as a URL.
    let err = crate::template::render_url(
        "{{ .Env.BASE }}/{{ .Tag | nosuchfilter }}?token=LITTOK&page=2",
        &vars,
    )
    .unwrap_err();
    let shown = format!("{err:#}");
    assert!(!shown.contains("LIT"), "{shown}");
    assert!(
        shown.contains("1 | {{ Env.BASE }}/{{ Tag | nosuchfilter }}?token=<redacted>&page=2"),
        "{shown}"
    );

    let plain = "note ci:LIT {{ .Tag | nosuchfilter }}";
    assert!(message(plain).contains("1 | note ci:LIT {{ Tag | nosuchfilter }}"));
    assert!(message(plain).contains(plain));
}
