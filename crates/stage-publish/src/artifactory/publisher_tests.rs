#![allow(clippy::field_reassign_with_default)]

use super::*;
use anodizer_core::test_helpers::TestContextBuilder;
use anodizer_core::{PreflightCheck, PublishEvidence, Publisher, PublisherGroup};

#[test]
fn artifactory_publisher_classification() {
    let p = ArtifactoryPublisher::new();
    assert_eq!(p.name(), "artifactory");
    assert_eq!(p.group(), PublisherGroup::Assets);
    assert!(!p.required());
    assert_eq!(p.rollback_scope_needed(), Some("ARTIFACTORY_TOKEN delete"));
}

#[test]
fn artifactory_preflight_defaults_to_pass() {
    let ctx = TestContextBuilder::new().build();
    let p = ArtifactoryPublisher::new();
    assert!(matches!(
        p.preflight(&ctx).expect("preflight ok"),
        PreflightCheck::Pass
    ));
}

#[test]
fn artifactory_rollback_warns_when_no_targets_recorded() {
    // Empty evidence drives rollback into the no-targets branch.
    // The capture checks that production actually invoked `log.warn`
    // with the helper-formatted message — a hand-constructed expected
    // string compared against the helper output would pass even if
    // the rollback body forgot the warn entirely.
    let capture = anodizer_core::log::LogCapture::new();
    let mut ctx = TestContextBuilder::new().build();
    ctx.with_log_capture(capture.clone());
    let evidence = PublishEvidence::new("artifactory");
    let p = ArtifactoryPublisher::new();
    assert!(p.rollback(&mut ctx, &evidence).is_ok());

    let warns = capture.warn_messages();
    assert!(
        warns.iter().any(|m| m.contains("artifactory")
            && m.contains("upload URLs")
            && m.contains("verify")),
        "expected captured warn naming publisher + target-noun + 'verify'; got: {warns:?}"
    );
}

/// The empty-evidence warn text comes from the shared helper. Tests
/// across the Assets-group publishers reuse this helper so the
/// message wording can be checked in one place.
#[test]
fn artifactory_rollback_empty_warning_msg_shape() {
    let ctx = anodizer_core::context::Context::test_fixture();
    let msg =
        crate::publisher_helpers::rollback_empty_warning_msg(&ctx, "artifactory", "upload URLs");
    assert!(
        msg.starts_with("no upload URLs recorded in artifactory evidence"),
        "{msg}"
    );
    assert!(msg.contains("upload URLs"), "{msg}");
    assert!(msg.contains("verify"), "{msg}");
    assert!(msg.contains("manually"), "{msg}");
}

/// Critical #1 — rollback must reuse the publish path's basic-auth
/// credentials, not narrowly read `ARTIFACTORY_TOKEN`. Verified at
/// the hook: the helper that resolves a given entry's credentials
/// returns the configured (username, password) for an entry whose
/// config carries them.
#[test]
fn artifactory_rollback_uses_publish_credentials() {
    use anodizer_core::config::{ArtifactoryConfig, Config};
    use anodizer_core::context::ContextOptions;
    let mut config = Config::default();
    config.artifactories = Some(vec![ArtifactoryConfig {
        name: Some("prod".to_string()),
        target: Some("https://art.example.com/repo/".to_string()),
        username: Some("deployer".to_string()),
        password: Some("hunter2".to_string()),
        ..Default::default()
    }]);
    let ctx = Context::new(config, ContextOptions::default());
    let resolved = resolve_rollback_credentials(&ctx, "prod")
        .expect("entry credentials must resolve via publish-path helper");
    assert_eq!(resolved.0, "deployer");
    assert_eq!(resolved.1, "hunter2");
}

/// Critical #3 — 404 / 410 on DELETE classify as already-absent so a
/// re-run after a partial rollback does not print false failures.
#[test]
fn artifactory_rollback_treats_404_as_already_absent() {
    let outcome = classify_delete_status(reqwest::StatusCode::NOT_FOUND);
    assert!(matches!(outcome, DeleteOutcome::AlreadyAbsent));
    let outcome = classify_delete_status(reqwest::StatusCode::GONE);
    assert!(matches!(outcome, DeleteOutcome::AlreadyAbsent));
}

/// 2xx → Deleted; everything else → Failed (so 5xx still shows up as
/// a failure for the operator).
#[test]
fn artifactory_rollback_classifies_status_buckets() {
    assert!(matches!(
        classify_delete_status(reqwest::StatusCode::OK),
        DeleteOutcome::Deleted
    ));
    assert!(matches!(
        classify_delete_status(reqwest::StatusCode::NO_CONTENT),
        DeleteOutcome::Deleted
    ));
    assert!(matches!(
        classify_delete_status(reqwest::StatusCode::UNAUTHORIZED),
        DeleteOutcome::Failed(_)
    ));
    assert!(matches!(
        classify_delete_status(reqwest::StatusCode::INTERNAL_SERVER_ERROR),
        DeleteOutcome::Failed(_)
    ));
}

/// Round-trip the structured (entry, url) JSON shape so a future
/// schema change cannot silently break rollback's entry lookup.
#[test]
fn artifactory_rollback_target_extra_roundtrips() {
    let targets = vec![
        ArtifactoryTarget {
            entry: "prod".to_string(),
            url: "https://art.example.com/repo/foo.tar.gz".to_string(),
            url_carries_secret: false,
            auth_used: None,
            uploader: None,
            headers: Vec::new(),
            client_cert: false,
        },
        ArtifactoryTarget {
            entry: "staging".to_string(),
            url: "https://art.example.com/staging/bar.zip".to_string(),
            url_carries_secret: false,
            auth_used: None,
            uploader: None,
            headers: Vec::new(),
            client_cert: false,
        },
    ];
    let encoded = encode_artifactory_targets(&targets);
    let decoded = decode_artifactory_targets(&encoded);
    assert_eq!(decoded, targets);
}

#[test]
fn artifactory_target_extra_carries_no_secret_material() {
    // Structural check: build typed evidence with a populated
    // variant and assert (a) no credential-shaped keys appear AND
    // (b) the operator-public upload coordinates are preserved.
    let mut e = anodizer_core::PublishEvidence::new("artifactory");
    e.extra = encode_artifactory_targets(&[ArtifactoryTarget {
        entry: "prod".into(),
        url: "https://art.example.com/repo/foo.tar.gz".into(),
        url_carries_secret: false,
        auth_used: None,
        uploader: None,
        headers: Vec::new(),
        client_cert: false,
    }]);
    let s = serde_json::to_string(&e).expect("serialize");
    assert!(!s.contains("\"token\":"), "{s}");
    assert!(!s.contains("\"password\":"), "{s}");
    assert!(!s.contains("\"pat\":"), "{s}");
    assert!(!s.contains("\"username\":"), "{s}");
    assert!(!s.contains("\"private_key\":"), "{s}");
    assert!(!s.contains("\"secret\":"), "{s}");
    assert!(!s.contains("\"api_key\":"), "{s}");
    // Positive shape: operator-public coordinates present.
    assert!(s.contains("\"entry\":\"prod\""), "{s}");
    assert!(
        s.contains("\"url\":\"https://art.example.com/repo/foo.tar.gz\""),
        "{s}"
    );
}

/// A non-Artifactory variant decodes to an empty vec so rollback
/// falls back to URL-only deletion without panicking.
#[test]
fn artifactory_rollback_target_extra_tolerates_missing_field() {
    assert!(decode_artifactory_targets(&anodizer_core::PublishEvidenceExtra::Empty).is_empty());
    // Wrong variant: a homebrew evidence is not an artifactory
    // evidence — defensive isolation between publishers.
    let homebrew = anodizer_core::PublishEvidenceExtra::Homebrew(
        anodizer_core::publish_evidence::HomebrewExtra {
            homebrew_targets: Vec::new(),
        },
    );
    assert!(decode_artifactory_targets(&homebrew).is_empty());
}

// parallel_delete — live DELETE fan-out classification

use anodizer_core::log::{StageLogger, Verbosity};
use anodizer_core::test_helpers::scripted_responder::{ScriptedRoute, spawn_scripted_responder};

fn delete_client() -> reqwest::blocking::Client {
    anodizer_core::http::blocking_client(std::time::Duration::from_secs(5)).expect("client")
}

/// A 2xx DELETE is counted as deleted and the request reaches the
/// wire as an actual HTTP DELETE.
#[test]
fn parallel_delete_2xx_counts_as_deleted() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, log_recorder) = spawn_scripted_responder(vec![ScriptedRoute {
        method: "DELETE",
        path_pattern: "/repo/gone.tar.gz",
        response: "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n",
        times: None,
    }]);
    let log = StageLogger::new("artifactory", Verbosity::Quiet);
    let jobs = vec![RollbackJob {
        url: anodizer_core::http::RenderedUrl::new(
            format!("http://{addr}/repo/gone.tar.gz"),
            false,
        ),
        client: delete_client(),
        headers: Vec::new(),
        basic_auth: Some(("u".to_string(), "p".to_string())),
        bearer: None,
        unproven_404: None,
    }];
    let DeleteTally {
        deleted,
        already_absent: absent,
        failed,
        ..
    } = parallel_delete(&jobs, &log);
    assert_eq!((deleted, absent, failed.len()), (1, 0, 0));

    let entries = log_recorder.lock().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].method, "DELETE");
    assert_eq!(entries[0].path, "/repo/gone.tar.gz");
}

/// A 404 DELETE classifies as already-absent (not failed), so a
/// re-run after a partial rollback doesn't print phantom failures.
#[test]
fn parallel_delete_404_counts_as_already_absent() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, _log) = spawn_scripted_responder(vec![ScriptedRoute {
        method: "DELETE",
        path_pattern: "/repo/missing.tar.gz",
        response: "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
        times: None,
    }]);
    let log = StageLogger::new("artifactory", Verbosity::Quiet);
    let jobs = vec![RollbackJob {
        url: anodizer_core::http::RenderedUrl::new(
            format!("http://{addr}/repo/missing.tar.gz"),
            false,
        ),
        client: delete_client(),
        headers: Vec::new(),
        basic_auth: None,
        bearer: Some("tok".to_string()),
        unproven_404: None,
    }];
    let DeleteTally {
        deleted,
        already_absent: absent,
        failed,
        ..
    } = parallel_delete(&jobs, &log);
    assert_eq!((deleted, absent, failed.len()), (0, 1, 0));
}

/// A 5xx DELETE classifies as failed and emits an operator-facing
/// warn naming the URL.
#[test]
fn parallel_delete_5xx_counts_as_failed_and_warns() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, _log) = spawn_scripted_responder(vec![ScriptedRoute {
        method: "DELETE",
        path_pattern: "/repo/boom.tar.gz",
        response: "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n",
        times: None,
    }]);
    let capture = anodizer_core::log::LogCapture::new();
    let log =
        StageLogger::new("artifactory", Verbosity::Quiet).with_capture_handle(capture.clone());
    let url = format!("http://{addr}/repo/boom.tar.gz");
    let jobs = vec![RollbackJob {
        url: anodizer_core::http::RenderedUrl::new(url.clone(), false),
        client: delete_client(),
        headers: Vec::new(),
        basic_auth: Some(("u".to_string(), "p".to_string())),
        bearer: None,
        unproven_404: None,
    }];
    let DeleteTally {
        deleted,
        already_absent: absent,
        failed,
        ..
    } = parallel_delete(&jobs, &log);
    assert_eq!((deleted, absent, failed.len()), (0, 0, 1));
    assert!(
        capture
            .warn_messages()
            .iter()
            .any(|m| m.contains("boom.tar.gz") && m.contains("manual cleanup")),
        "expected failed-DELETE warn naming the URL; got: {:?}",
        capture.warn_messages()
    );
}

/// A transport error (connection refused — no responder listening)
/// counts as failed and emits a transport-error warn.
#[test]
fn parallel_delete_transport_error_counts_as_failed() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let capture = anodizer_core::log::LogCapture::new();
    let log =
        StageLogger::new("artifactory", Verbosity::Quiet).with_capture_handle(capture.clone());
    // Port 1 on loopback refuses connections.
    let jobs = vec![RollbackJob {
        url: anodizer_core::http::RenderedUrl::new(
            "http://127.0.0.1:1/repo/unreachable.tar.gz".to_string(),
            false,
        ),
        client: delete_client(),
        headers: Vec::new(),
        basic_auth: None,
        bearer: Some("tok".to_string()),
        unproven_404: None,
    }];
    let DeleteTally {
        deleted,
        already_absent: absent,
        failed,
        ..
    } = parallel_delete(&jobs, &log);
    assert_eq!((deleted, absent, failed.len()), (0, 0, 1));
    assert!(
        capture
            .warn_messages()
            .iter()
            .any(|m| m.contains("transport error")),
        "expected transport-error warn; got: {:?}",
        capture.warn_messages()
    );
}

/// A mixed batch larger than ROLLBACK_PARALLELISM exercises the
/// chunked fan-out and aggregates every bucket correctly.
#[test]
fn parallel_delete_mixed_batch_aggregates_all_buckets() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, _log) = spawn_scripted_responder(vec![
        ScriptedRoute {
            method: "DELETE",
            path_pattern: "/ok1",
            response: "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
            times: None,
        },
        ScriptedRoute {
            method: "DELETE",
            path_pattern: "/ok2",
            response: "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n",
            times: None,
        },
        ScriptedRoute {
            method: "DELETE",
            path_pattern: "/gone",
            response: "HTTP/1.1 410 Gone\r\nContent-Length: 0\r\n\r\n",
            times: None,
        },
        ScriptedRoute {
            method: "DELETE",
            path_pattern: "/bad",
            response: "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n",
            times: None,
        },
    ]);
    let log = StageLogger::new("artifactory", Verbosity::Quiet);
    let mk = |p: &str| RollbackJob {
        url: anodizer_core::http::RenderedUrl::new(format!("http://{addr}{p}"), false),
        client: delete_client(),
        headers: Vec::new(),
        basic_auth: Some(("u".to_string(), "p".to_string())),
        bearer: None,
        unproven_404: None,
    };
    // Five jobs > ROLLBACK_PARALLELISM (4) so the chunking loop runs
    // more than once. `/ok1` repeated produces two deletes.
    let jobs = vec![mk("/ok1"), mk("/ok2"), mk("/gone"), mk("/bad"), mk("/ok1")];
    let DeleteTally {
        deleted,
        already_absent: absent,
        failed,
        ..
    } = parallel_delete(&jobs, &log);
    assert_eq!(deleted, 3, "ok1 + ok2 + ok1");
    assert_eq!(absent, 1, "410 Gone");
    assert_eq!(failed.len(), 1, "403 Forbidden");
}

/// Full rollback through the Publisher trait: structured evidence
/// resolves per-entry basic auth and issues a live DELETE that the
/// responder records, then logs the summary line.
#[test]
fn rollback_issues_delete_for_recorded_url() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use anodizer_core::config::{ArtifactoryConfig, Config};
    use anodizer_core::context::ContextOptions;
    let (addr, log_recorder) = spawn_scripted_responder(vec![ScriptedRoute {
        method: "DELETE",
        path_pattern: "/repo/foo.tar.gz",
        response: "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n",
        times: None,
    }]);
    let url = format!("http://{addr}/repo/foo.tar.gz");

    let mut config = Config::default();
    config.artifactories = Some(vec![ArtifactoryConfig {
        name: Some("prod".to_string()),
        target: Some(format!("http://{addr}/repo/")),
        username: Some("deployer".to_string()),
        password: Some("hunter2".to_string()),
        ..Default::default()
    }]);
    let mut ctx = Context::new(config, ContextOptions::default());

    let mut evidence = PublishEvidence::new("artifactory");
    evidence.artifact_paths = vec![std::path::PathBuf::from(&url)];
    evidence.extra = encode_artifactory_targets(&[ArtifactoryTarget {
        entry: "prod".to_string(),
        url: url.clone(),
        url_carries_secret: false,
        auth_used: None,
        uploader: None,
        headers: Vec::new(),
        client_cert: false,
    }]);

    let p = ArtifactoryPublisher::new();
    p.rollback(&mut ctx, &evidence).expect("rollback ok");

    let entries = log_recorder.lock().unwrap();
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(entries[0].method, "DELETE");
    assert_eq!(entries[0].path, "/repo/foo.tar.gz");
}

/// The URL-only rollback sends the `ARTIFACTORY_TOKEN` bearer without the
/// whitespace around it, and a token that is only whitespace falls through to
/// `ARTIFACTORY_SECRET`.
#[test]
fn rollback_sends_the_env_bearer_trimmed() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let bearer_for = |env: anodizer_core::MapEnvSource| -> Option<String> {
        let (addr, log_recorder) = spawn_scripted_responder(vec![ScriptedRoute {
            method: "DELETE",
            path_pattern: "/repo/foo.tar.gz",
            response: "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n",
            times: None,
        }]);
        let mut ctx = TestContextBuilder::new().build();
        ctx.set_env_source(env);
        let mut evidence = PublishEvidence::new("artifactory");
        evidence.artifact_paths = vec![std::path::PathBuf::from(format!(
            "http://{addr}/repo/foo.tar.gz"
        ))];
        ArtifactoryPublisher::new()
            .rollback(&mut ctx, &evidence)
            .expect("rollback ok");
        let entries = log_recorder.lock().unwrap();
        entries
            .first()
            .and_then(|e| e.header("Authorization"))
            .map(str::to_string)
    };

    assert_eq!(
        bearer_for(anodizer_core::MapEnvSource::new().with("ARTIFACTORY_TOKEN", "  tok \n"))
            .as_deref(),
        Some("Bearer tok")
    );
    assert_eq!(
        bearer_for(
            anodizer_core::MapEnvSource::new()
                .with("ARTIFACTORY_TOKEN", " \t\n")
                .with("ARTIFACTORY_SECRET", "sec")
        )
        .as_deref(),
        Some("Bearer sec")
    );
}

/// A URL recorded as carrying a secret is named by its origin on every
/// rollback line, and a URL no target names is treated the same way.
#[test]
fn a_rollback_delete_names_a_secret_url_by_its_origin() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    const SECRET: &str = "GISTSECRETid4242";
    let url = format!("http://127.0.0.1:1/repo/{SECRET}/app.tar.gz");
    let targets = [ArtifactoryTarget {
        entry: "prod".to_string(),
        url: url.clone(),
        url_carries_secret: true,
        auth_used: None,
        uploader: None,
        headers: Vec::new(),
        client_cert: false,
    }];
    let capture = anodizer_core::log::LogCapture::new();
    let log =
        StageLogger::new("artifactory", Verbosity::Verbose).with_capture_handle(capture.clone());
    let vars = anodizer_core::template::TemplateVars::new();
    let jobs = vec![
        RollbackJob {
            url: recorded_url(&targets, &url, &vars).expect("a recorded URL"),
            client: delete_client(),
            headers: Vec::new(),
            basic_auth: None,
            bearer: None,
            unproven_404: None,
        },
        RollbackJob {
            url: recorded_url(
                &targets,
                &format!("http://127.0.0.1:1/other/{SECRET}"),
                &vars,
            )
            .expect("a URL no target names"),
            client: delete_client(),
            headers: Vec::new(),
            basic_auth: None,
            bearer: None,
            unproven_404: None,
        },
    ];
    let failed = parallel_delete(&jobs, &log).failed;
    assert_eq!(failed.len(), 2);
    let lines: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("DELETE http://127.0.0.1:1 transport error")),
        "{lines:#?}"
    );
    assert!(lines.iter().all(|l| !l.contains(SECRET)), "{lines:#?}");
}

/// A URL no target names is rendered again through the one recorded-URL
/// resolver: a template whose variable this run lacks is refused instead of
/// sent with an empty value, and renders once the variable is set.
#[test]
fn an_untracked_template_url_with_an_unset_variable_is_refused() {
    let url = "https://art.example.com/{{ .Env.ART_TOKEN }}/app.tar.gz";
    let mut vars = anodizer_core::template::TemplateVars::new();
    let err = recorded_url(&[], url, &vars).expect_err("ART_TOKEN is unset");
    assert!(
        format!("{err:#}").contains("ART_TOKEN not set in this run"),
        "{err:#}"
    );
    vars.set_env("ART_TOKEN", "t0k");
    let rendered = recorded_url(&[], url, &vars).expect("ART_TOKEN is set");
    assert_eq!(rendered.as_str(), "https://art.example.com/t0k/app.tar.gz");
    assert!(
        !rendered.display().contains("t0k"),
        "{}",
        rendered.display()
    );
}

/// A record written before `url_carries_secret` existed is read as
/// carrying one, so its rollback names the URL by its origin only.
#[test]
fn an_old_record_without_the_flag_is_rolled_back_naming_only_the_origin() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use anodizer_core::config::{ArtifactoryConfig, Config};
    use anodizer_core::context::ContextOptions;
    let (addr, log_recorder) = spawn_scripted_responder(vec![ScriptedRoute {
        method: "DELETE",
        path_pattern: "/repo/S3CRETpath42/foo.tar.gz",
        response: "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
        times: None,
    }]);
    let url = format!("http://{addr}/repo/S3CRETpath42/foo.tar.gz");
    let mut config = Config::default();
    config.artifactories = Some(vec![ArtifactoryConfig {
        name: Some("prod".to_string()),
        target: Some(format!("http://{addr}/repo/")),
        username: Some("deployer".to_string()),
        password: Some("hunter2".to_string()),
        ..Default::default()
    }]);
    let mut ctx = Context::new(config, ContextOptions::default());
    let capture = anodizer_core::log::LogCapture::new();
    ctx.with_log_capture(capture.clone());
    let target: ArtifactoryTarget =
        serde_json::from_value(serde_json::json!({ "entry": "prod", "url": url }))
            .expect("an old record decodes");
    assert!(target.url_carries_secret);
    assert!(ArtifactoryTarget::default().url_carries_secret);
    let mut evidence = PublishEvidence::new("artifactory");
    evidence.artifact_paths = vec![std::path::PathBuf::from(&url)];
    evidence.extra = encode_artifactory_targets(&[target]);
    let err = ArtifactoryPublisher::new()
        .rollback(&mut ctx, &evidence)
        .expect_err("an old record's 404 cannot show the file absent");
    assert!(
        err.downcast_ref::<anodizer_core::AbsenceUnproven>()
            .is_some(),
        "{err:#}"
    );
    assert!(!format!("{err:#}").contains("S3CRETpath42"), "{err:#}");
    assert_eq!(log_recorder.lock().unwrap().len(), 1, "the DELETE alone");
    let lines: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
    assert!(
        lines.iter().all(|m| !m.contains("S3CRETpath42")),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|m| m.contains(&format!("DELETE http://{addr} returned HTTP 404"))),
        "{lines:?}"
    );
}

/// What a rollback makes of one DELETE answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Read {
    Absent,
    LeftInPlace,
    Unproven,
}

/// One answer a rollback DELETE can get, as the uploads and artifactory
/// rollbacks read it.
struct DeleteAnswer {
    case: &'static str,
    auth_used: Option<bool>,
    /// The user the record says the upload authenticated as.
    uploader: Option<&'static str>,
    /// `<PREFIX>_PROD_USERNAME=deployer` and its secret are set.
    credential: bool,
    delete: &'static str,
    /// A GET of the file's directory answers 200, which proves nothing.
    directory_answers: bool,
    read: Read,
    /// `ARTIFACTORY_TOKEN` is set, another identity than the entry's.
    bearer: bool,
    /// The custom headers the record says the upload sent.
    recorded_headers: &'static [&'static str],
    /// The custom header the entry configures now, as `(name, value)`.
    header: Option<(&'static str, &'static str)>,
    /// The record says the upload presented a client certificate.
    recorded_cert: bool,
}

const NOT_FOUND: &str = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
const OK: &str = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";

/// Every answer a rollback DELETE can get, for uploads and for artifactory
/// alike: a 404 is already absent only when the request carried the user
/// the record says the upload authenticated as (or no credential for an
/// anonymous upload). A 404 to another user, to a record that names no
/// user, or to a record that does not say whether the upload authenticated
/// cannot tell an absent file from one the credential cannot see, whatever
/// any other path answers. An upload that authenticated with a custom header
/// or a client certificate alone names no user either: its DELETE carries
/// the same header, and its 404 is unproven, as is one whose header or
/// certificate the entry no longer configures. A 401 and a 403 leave the
/// target in place, and
/// an authenticated upload whose credential no longer resolves is not sent
/// at all.
#[test]
fn a_rollback_delete_reads_absent_only_from_an_answer_the_credential_can_see() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let answer = |case, auth_used, uploader, credential, delete, read| DeleteAnswer {
        case,
        auth_used,
        uploader,
        credential,
        delete,
        directory_answers: false,
        read,
        bearer: false,
        recorded_headers: &[],
        header: None,
        recorded_cert: false,
    };
    let answers = [
        answer(
            "404 to the uploading user",
            Some(true),
            Some("deployer"),
            true,
            NOT_FOUND,
            Read::Absent,
        ),
        answer(
            "404 to an anonymous upload's anonymous DELETE",
            Some(false),
            None,
            false,
            NOT_FOUND,
            Read::Absent,
        ),
        answer(
            "404 to another user",
            Some(true),
            Some("releaser"),
            true,
            NOT_FOUND,
            Read::Unproven,
        ),
        answer(
            "404, the record names no user",
            Some(true),
            None,
            true,
            NOT_FOUND,
            Read::Unproven,
        ),
        answer(
            "old record, credential, 404",
            None,
            None,
            true,
            NOT_FOUND,
            Read::Unproven,
        ),
        DeleteAnswer {
            directory_answers: true,
            ..answer(
                "old record, 404, the directory answers 200",
                None,
                None,
                true,
                NOT_FOUND,
                Read::Unproven,
            )
        },
        answer(
            "old record, no credential, 404",
            None,
            None,
            false,
            NOT_FOUND,
            Read::Unproven,
        ),
        DeleteAnswer {
            recorded_headers: &["X-Api-Key"],
            header: Some(("X-Api-Key", "k3y-value")),
            ..answer(
                "404 to a custom-header upload's DELETE with the same header",
                Some(true),
                None,
                false,
                NOT_FOUND,
                Read::Unproven,
            )
        },
        DeleteAnswer {
            recorded_headers: &["Authorization"],
            header: Some(("Authorization", "Bearer b3arer-token")),
            ..answer(
                "404 to a bearer-header upload's DELETE with the same header",
                Some(true),
                None,
                false,
                NOT_FOUND,
                Read::Unproven,
            )
        },
        DeleteAnswer {
            recorded_headers: &["X-Api-Key"],
            header: Some(("X-Api-Key", "k3y-value")),
            ..answer(
                "404 to the uploading user, who also sent a header the entry still renders",
                Some(true),
                Some("deployer"),
                true,
                NOT_FOUND,
                Read::Absent,
            )
        },
        DeleteAnswer {
            recorded_headers: &["Authorization"],
            ..answer(
                "404, the upload sent a bearer header the entry no longer configures",
                Some(true),
                None,
                false,
                NOT_FOUND,
                Read::Unproven,
            )
        },
        DeleteAnswer {
            recorded_cert: true,
            ..answer(
                "404, the upload presented a client certificate the entry no longer configures",
                Some(true),
                None,
                false,
                NOT_FOUND,
                Read::Unproven,
            )
        },
        DeleteAnswer {
            recorded_headers: &["X-Api-Key"],
            recorded_cert: true,
            ..answer(
                "404 to the uploading user, who also sent a header and a certificate now gone",
                Some(true),
                Some("deployer"),
                true,
                NOT_FOUND,
                Read::Unproven,
            )
        },
        answer(
            "401",
            Some(true),
            Some("deployer"),
            true,
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n",
            Read::LeftInPlace,
        ),
        answer(
            "403",
            Some(true),
            Some("deployer"),
            true,
            "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n",
            Read::LeftInPlace,
        ),
    ];
    for publisher in ["uploads", "artifactory"] {
        for answer in &answers {
            let mut routes = vec![ScriptedRoute {
                method: "DELETE",
                path_pattern: "/repo/1.0.0/app.tar.gz",
                response: answer.delete,
                times: None,
            }];
            if answer.directory_answers {
                routes.push(ScriptedRoute {
                    method: "GET",
                    path_pattern: "/repo/1.0.0/",
                    response: OK,
                    times: None,
                });
            }
            let (addr, req_log) = spawn_scripted_responder(routes);
            let (res, unsent) = roll_back_one(publisher, addr, answer);
            let calls = req_log.lock().unwrap().len();
            assert_eq!(calls, 1, "{publisher}: {}: the DELETE alone", answer.case);
            assert!(!unsent, "{publisher}: {}", answer.case);
            let read = match &res {
                Ok(()) => Read::Absent,
                Err(e) if e.downcast_ref::<anodizer_core::AbsenceUnproven>().is_some() => {
                    assert!(
                        format!("{e:#}").starts_with(&format!(
                            "{publisher} rollback could not show 1 target absent"
                        )),
                        "{publisher}: {}: {e:#}",
                        answer.case
                    );
                    Read::Unproven
                }
                Err(e) => {
                    let text = format!("{e:#}");
                    assert!(
                        text.starts_with(&format!("{publisher} rollback left 1 target in place")),
                        "{publisher}: {}: {text}",
                        answer.case
                    );
                    Read::LeftInPlace
                }
            };
            assert_eq!(read, answer.read, "{publisher}: {}: {res:?}", answer.case);
            let sent = &req_log.lock().unwrap()[0];
            if let Some((name, value)) = answer.header {
                assert_eq!(
                    sent.header(name),
                    Some(value),
                    "{publisher}: {}: the DELETE carries the header the upload sent",
                    answer.case
                );
            }
            if answer.uploader.is_none()
                && (!answer.recorded_headers.is_empty() || answer.recorded_cert)
            {
                assert_eq!(
                    sent.header("Authorization").is_some(),
                    answer.header.is_some_and(|(n, _)| n == "Authorization"),
                    "{publisher}: {}: no basic credential on a header-only upload",
                    answer.case
                );
            }
        }

        // An upload that authenticated is never deleted with another
        // credential, or with none: the row keeps the tags and sends nothing.
        let (addr, req_log) = spawn_scripted_responder(vec![ScriptedRoute {
            method: "DELETE",
            path_pattern: "/repo/1.0.0/app.tar.gz",
            response: NOT_FOUND,
            times: None,
        }]);
        let (res, unsent) = roll_back_one(
            publisher,
            addr,
            &DeleteAnswer {
                bearer: true,
                ..answer(
                    "credential unset",
                    Some(true),
                    Some("deployer"),
                    false,
                    NOT_FOUND,
                    Read::LeftInPlace,
                )
            },
        );
        assert!(res.is_err(), "{publisher}");
        assert!(
            unsent,
            "{publisher}: the scope check names the missing credential"
        );
        assert_eq!(req_log.lock().unwrap().len(), 0, "{publisher}");
    }
}

/// Roll back one recorded upload of `publisher` at `addr` the way
/// `answer` describes. Returns the rollback's result and
/// whether `missing_rollback_scope_for` names a missing credential.
fn roll_back_one(
    publisher: &str,
    addr: std::net::SocketAddr,
    answer: &DeleteAnswer,
) -> (anyhow::Result<()>, bool) {
    use anodizer_core::config::{ArtifactoryConfig, Config, UploadConfig};
    let url = format!("http://{addr}/repo/1.0.0/app.tar.gz");
    let mut env = anodizer_core::MapEnvSource::new();
    if answer.bearer {
        env = env.with("ARTIFACTORY_TOKEN", "other-identity");
    }
    if answer.credential {
        env = env
            .with("ARTIFACTORY_PROD_USERNAME", "deployer")
            .with("ARTIFACTORY_PROD_SECRET", "tok")
            .with("UPLOAD_PROD_USERNAME", "deployer")
            .with("UPLOAD_PROD_SECRET", "tok");
    }
    let mut config = Config::default();
    let custom_headers = answer.header.map(|(name, value)| {
        std::collections::HashMap::from([(name.to_string(), value.to_string())])
    });
    config.artifactories = Some(vec![ArtifactoryConfig {
        name: Some("prod".to_string()),
        target: Some(format!("http://{addr}/repo/")),
        custom_headers: custom_headers.clone(),
        ..Default::default()
    }]);
    config.uploads = Some(vec![UploadConfig {
        name: Some("prod".to_string()),
        target: format!("http://{addr}/repo/"),
        custom_headers,
        ..Default::default()
    }]);
    let mut ctx = TestContextBuilder::new().build();
    ctx.config = config;
    ctx.set_env_source(env);
    let mut evidence = PublishEvidence::new(publisher);
    evidence.artifact_paths = vec![std::path::PathBuf::from(&url)];
    evidence.extra = encode_artifactory_targets(&[ArtifactoryTarget {
        entry: "prod".to_string(),
        url,
        url_carries_secret: false,
        auth_used: answer.auth_used,
        uploader: answer.uploader.map(str::to_string),
        headers: answer
            .recorded_headers
            .iter()
            .map(|h| h.to_string())
            .collect(),
        client_cert: answer.recorded_cert,
    }]);
    let p: Box<dyn Publisher> = if publisher == "uploads" {
        Box::new(crate::uploads::UploadsPublisher::new())
    } else {
        Box::new(ArtifactoryPublisher::new())
    };
    let missing = p.missing_rollback_scope_for(&mut ctx, &evidence).is_some();
    (p.rollback(&mut ctx, &evidence), missing)
}
