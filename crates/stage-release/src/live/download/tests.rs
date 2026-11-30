use anodizer_core::test_helpers::responder::{
    canned_http_response, spawn_capturing_http_responder_with, spawn_oneshot_http_responder_bytes,
    spawn_oneshot_http_responder_with,
};

use super::*;

fn source(url: String) -> LiveAssetSource {
    LiveAssetSource {
        url,
        auth: Some(("Authorization", "Bearer secret-token".to_string())),
    }
}

#[test]
fn a_redirect_to_another_host_is_followed_without_the_credential() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (storage, storage_seen) = spawn_capturing_http_responder_with(|_| {
        vec![canned_http_response("200 OK", "abc  a.tar.gz\n").to_string()]
    });
    let (api, api_seen) = spawn_capturing_http_responder_with(move |_| {
        vec![format!(
            "HTTP/1.1 302 Found\r\nLocation: http://localhost:{}/blob\r\nContent-Length: 0\r\n\r\n",
            storage.port()
        )]
    });
    let text =
        read_live_text(&source(format!("http://{api}/asset")), "checksums.txt").expect("read");
    assert_eq!(text, "abc  a.tar.gz\n");
    let api_seen = api_seen.lock().unwrap();
    let storage_seen = storage_seen.lock().unwrap();
    assert!(api_seen[0].contains("secret-token"), "{api_seen:?}");
    assert!(
        !storage_seen[0].contains("secret-token"),
        "{storage_seen:?}"
    );
}

#[test]
fn an_answer_past_the_cap_is_refused() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, _) = spawn_oneshot_http_responder_with(|_| {
        let body = "a".repeat(LIVE_ASSET_CAP as usize + 1);
        vec![format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )]
    });
    let err = read_live_text(&source(format!("http://{addr}/x")), "checksums.txt").unwrap_err();
    assert!(format!("{err:#}").contains("is longer than"), "{err:#}");
}

#[test]
fn an_answer_that_is_not_text_or_not_found_is_an_error() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let mut not_text = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n".to_vec();
    not_text.extend([0xff, 0xfe]);
    let (addr, _) = spawn_oneshot_http_responder_bytes(vec![not_text]);
    let err = read_live_text(&source(format!("http://{addr}/x")), "checksums.txt").unwrap_err();
    assert!(format!("{err:#}").contains("is not UTF-8 text"), "{err:#}");

    let (addr, _) = spawn_oneshot_http_responder_with(|_| {
        vec![canned_http_response("404 Not Found", "").to_string()]
    });
    let err = read_live_text(&source(format!("http://{addr}/x")), "checksums.txt").unwrap_err();
    assert!(format!("{err:#}").contains("HTTP 404"), "{err:#}");
}

#[test]
fn an_origin_names_scheme_host_and_port() {
    assert_eq!(
        origin_of("https://API.github.com/x").as_deref(),
        Some("https://api.github.com:443")
    );
    assert_eq!(origin_of("not a url"), None);
}
