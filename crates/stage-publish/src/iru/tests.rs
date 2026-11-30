use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anodizer_core::artifact::{Artifact, ArtifactKind};
use anodizer_core::config::{
    CrateConfig, HumanDuration, IruConfig, IruInstallType, RetryConfig, StringOrBool,
};
use anodizer_core::context::Context;
use anodizer_core::log::{LogCapture, LogLevel};
use anodizer_core::publish_evidence::{IruExtra, IruMode, IruTargetSnapshot};
use anodizer_core::test_helpers::TestContextBuilder;
use anodizer_core::test_helpers::scripted_responder::{
    RequestLog, ScriptedRoute, spawn_scripted_responder_with,
};
use anodizer_core::{
    PreflightCheck, PublishEvidence, PublishEvidenceExtra, Publisher, PublisherOutcome,
    ReconcileState, SkipReason,
};

use super::IruPublisher;
use super::publish::{resolve_token, select};

const APPS: &str = "/api/v1/library/custom-apps";
const UPLOAD: &str = "/api/v1/library/custom-apps/upload";
const DARWIN: &str = "aarch64-apple-darwin";

type Requests = Arc<Mutex<Vec<RequestLog>>>;

/// A full HTTP response with a JSON body, kept for the life of the test
/// binary as the responder needs.
fn reply(status: &str, body: &str) -> &'static str {
    Box::leak(
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .into_boxed_str(),
    )
}

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

fn route(
    method: &'static str,
    path: &'static str,
    response: &'static str,
    times: Option<usize>,
) -> ScriptedRoute {
    ScriptedRoute {
        method,
        path_pattern: path,
        response,
        times,
    }
}

/// The step 1 answer: an upload location on the same responder.
fn ticket(addr: std::net::SocketAddr, file_key: &str) -> &'static str {
    reply(
        "200 OK",
        &format!(
            r#"{{"post_url":"http://{addr}/s3","post_data":{{"key":"uploads/k1","policy":"p0"}},"file_key":"{file_key}"}}"#
        ),
    )
}

const S3_OK: &str = "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n";
const EMPTY_LIST: &str = "{\"results\":[],\"next\":null}";

/// Routes for one clean create: an empty library, the upload ticket, the
/// S3 answer and a 201 for the create.
fn create_routes(addr: std::net::SocketAddr) -> Vec<ScriptedRoute> {
    vec![
        route("GET", APPS, reply("200 OK", EMPTY_LIST), None),
        route("POST", UPLOAD, ticket(addr, "fk-1"), None),
        route("POST", "/s3", S3_OK, None),
        route(
            "POST",
            APPS,
            reply("201 Created", r#"{"id":"item-1","name":"demo"}"#),
            None,
        ),
    ]
}

fn fast_retry() -> RetryConfig {
    RetryConfig {
        attempts: 3,
        delay: HumanDuration(std::time::Duration::from_millis(1)),
        max_delay: HumanDuration(std::time::Duration::from_millis(5)),
        max_elapsed: None,
    }
}

/// Write `bytes` to `dir/name` and return a darwin artifact of `kind` for it.
fn file_artifact(dir: &Path, name: &str, kind: ArtifactKind, bytes: &[u8]) -> Artifact {
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    artifact(path, name, kind, Some(DARWIN), "demo")
}

fn artifact(
    path: PathBuf,
    name: &str,
    kind: ArtifactKind,
    target: Option<&str>,
    crate_name: &str,
) -> Artifact {
    Artifact {
        kind,
        path,
        name: name.to_string(),
        target: target.map(str::to_string),
        crate_name: crate_name.to_string(),
        metadata: Default::default(),
        size: None,
    }
}

fn base_cfg(base: &str) -> IruConfig {
    IruConfig {
        url: Some(base.to_string()),
        ..Default::default()
    }
}

/// A context holding `cfg` and `artifacts`, `IRU_API_TOKEN=tok` in a sealed
/// env, and a log capture.
fn ctx_with(cfg: IruConfig, artifacts: Vec<Artifact>) -> (Context, LogCapture) {
    ctx_with_env(cfg, artifacts, &[("IRU_API_TOKEN", "tok")], false)
}

fn ctx_with_env(
    cfg: IruConfig,
    artifacts: Vec<Artifact>,
    env: &[(&str, &str)],
    dry_run: bool,
) -> (Context, LogCapture) {
    ctx_tagged("v1.2.3", cfg, artifacts, env, dry_run)
}

fn ctx_tagged(
    tag: &str,
    cfg: IruConfig,
    artifacts: Vec<Artifact>,
    env: &[(&str, &str)],
    dry_run: bool,
) -> (Context, LogCapture) {
    let mut builder = TestContextBuilder::new()
        .project_name("demo")
        .tag(tag)
        .dry_run(dry_run)
        .parallelism(1)
        .sealed_env();
    for (k, v) in env {
        builder = builder.env(*k, *v);
    }
    let mut ctx = builder.build();
    for (k, v) in env {
        ctx.template_vars_mut().set_env(k, v);
    }
    ctx.config.iru = cfg;
    ctx.config.retry = Some(fast_retry());
    for a in artifacts {
        ctx.artifacts.add(a);
    }
    let capture = LogCapture::new();
    ctx.with_log_capture(capture.clone());
    (ctx, capture)
}

fn requests(log: &Requests) -> Vec<RequestLog> {
    log.lock().unwrap().clone()
}

fn calls(log: &Requests, method: &str, path: &str) -> Vec<RequestLog> {
    requests(log)
        .into_iter()
        .filter(|r| r.method == method && r.path == path)
        .collect()
}

fn messages(capture: &LogCapture) -> Vec<String> {
    capture.all_messages().into_iter().map(|(_, m)| m).collect()
}

fn has_message(capture: &LogCapture, needle: &str) -> bool {
    messages(capture).iter().any(|m| m.contains(needle))
}

fn targets(evidence: &PublishEvidence) -> Vec<IruTargetSnapshot> {
    match &evidence.extra {
        PublishEvidenceExtra::Iru(x) => x.iru_targets.clone(),
        _ => Vec::new(),
    }
}

/// The decoded fields of an `application/x-www-form-urlencoded` body.
fn form(body: &str) -> Vec<(String, String)> {
    reqwest::Url::parse(&format!("http://form.invalid/?{body}"))
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect()
}

fn form_value(body: &str, key: &str) -> Option<String> {
    form(body)
        .into_iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
}

fn run(ctx: &mut Context) -> anyhow::Result<PublishEvidence> {
    IruPublisher::new().run(ctx)
}

fn err_text(result: anyhow::Result<PublishEvidence>) -> String {
    format!("{:#}", result.expect_err("the run fails"))
}

// ---------------------------------------------------------------------------
// Steps and modes
// ---------------------------------------------------------------------------

#[test]
fn a_create_sends_the_three_steps_with_the_documented_bodies() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let dir = tempfile::tempdir().unwrap();
    let (addr, log) = spawn_scripted_responder_with(create_routes);
    let a = file_artifact(dir.path(), "demo.pkg", ArtifactKind::MacOsPackage, b"pkg");
    let (mut ctx, capture) = ctx_with(base_cfg(&format!("http://{addr}/")), vec![a]);

    let evidence = run(&mut ctx).expect("the create succeeds");

    let init = calls(&log, "POST", UPLOAD);
    assert_eq!(init.len(), 1);
    assert_eq!(init[0].header("authorization"), Some("Bearer tok"));
    let body: serde_json::Value = serde_json::from_str(&init[0].body).unwrap();
    assert_eq!(body, serde_json::json!({ "name": "demo.pkg" }));

    let s3 = calls(&log, "POST", "/s3");
    assert_eq!(s3.len(), 1);
    assert_eq!(s3[0].header("authorization"), None, "S3 gets no token");
    assert!(
        s3[0].header("content-length").is_some(),
        "S3 refuses chunked"
    );
    let key = s3[0].body.find("name=\"key\"").expect("post_data key");
    let policy = s3[0]
        .body
        .find("name=\"policy\"")
        .expect("post_data policy");
    let file = s3[0].body.find("name=\"file\"").expect("file part");
    assert!(key < file && policy < file, "the file goes last");
    assert!(s3[0].body.contains("filename=\"demo.pkg\""));

    let create = calls(&log, "POST", APPS);
    assert_eq!(create.len(), 1);
    assert_eq!(create[0].header("authorization"), Some("Bearer tok"));
    assert_eq!(
        form(&create[0].body),
        vec![
            ("file_key".to_string(), "fk-1".to_string()),
            ("name".to_string(), "demo".to_string()),
            ("install_type".to_string(), "package".to_string()),
            (
                "install_enforcement".to_string(),
                "install_once".to_string()
            ),
        ],
        "a create sends no field the config leaves unset"
    );

    let t = targets(&evidence);
    assert_eq!(t.len(), 1);
    assert_eq!(t[0].library_item_id, "item-1");
    assert_eq!(t[0].mode, IruMode::Created);
    assert_eq!(
        t[0].url,
        format!("http://{addr}"),
        "the trailing / is dropped"
    );
    assert_eq!(t[0].api_token_env_var, "IRU_API_TOKEN");
    assert_eq!(
        t[0].sha256,
        anodizer_core::hashing::sha256_file(&dir.path().join("demo.pkg")).unwrap()
    );
    assert!(has_message(
        &capture,
        &format!("uploaded Custom App demo to Iru http://{addr} (created item-1)")
    ));
    assert!(has_message(
        &capture,
        &format!("created 1 Custom App on Iru http://{addr}")
    ));
}

#[test]
fn the_install_type_is_derived_from_each_extension_on_create() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    for (file, kind, expected) in [
        ("demo.zip", ArtifactKind::Archive, "zip"),
        ("demo.pkg", ArtifactKind::MacOsPackage, "package"),
        ("demo.dmg", ArtifactKind::DiskImage, "image"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (addr, log) = spawn_scripted_responder_with(create_routes);
        let a = file_artifact(dir.path(), file, kind, b"bytes");
        let mut cfg = base_cfg(&format!("http://{addr}"));
        if expected == "zip" {
            cfg.unzip_location = Some("/Applications".to_string());
        }
        let (mut ctx, _) = ctx_with(cfg, vec![a]);
        run(&mut ctx).unwrap_or_else(|e| panic!("{file}: {e:#}"));
        let create = calls(&log, "POST", APPS);
        assert_eq!(
            form_value(&create[0].body, "install_type").as_deref(),
            Some(expected),
            "{file}"
        );
    }
}

#[test]
fn an_update_patches_the_escaped_id_with_only_the_file_key() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let dir = tempfile::tempdir().unwrap();
    let (addr, log) = spawn_scripted_responder_with(|addr| {
        vec![
            route("POST", UPLOAD, ticket(addr, "fk-new"), None),
            route("POST", "/s3", S3_OK, None),
            route(
                "PATCH",
                "/api/v1/library/custom-apps/a%20b%2Fc",
                reply("200 OK", r#"{"id":"a b/c","name":"Demo"}"#),
                None,
            ),
        ]
    });
    let a = file_artifact(dir.path(), "demo.pkg", ArtifactKind::MacOsPackage, b"pkg");
    let mut cfg = base_cfg(&format!("http://{addr}"));
    cfg.library_item_id = Some("a b/c".to_string());
    let (mut ctx, capture) = ctx_with(cfg, vec![a]);

    let evidence = run(&mut ctx).expect("the update succeeds");

    let patch = calls(&log, "PATCH", "/api/v1/library/custom-apps/a%20b%2Fc");
    assert_eq!(patch.len(), 1);
    assert_eq!(patch[0].body, "file_key=fk-new");
    assert!(calls(&log, "POST", APPS).is_empty(), "no create");
    let t = targets(&evidence);
    assert_eq!(t[0].mode, IruMode::Updated);
    assert_eq!(t[0].library_item_id, "a b/c");
    assert!(has_message(
        &capture,
        &format!("uploaded Custom App Demo to Iru http://{addr} (updated a b/c)")
    ));
    assert!(has_message(
        &capture,
        &format!("updated 1 Custom App on Iru http://{addr}")
    ));
}

#[test]
fn an_update_sends_the_configured_fields_an_empty_string_and_bools_as_words() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let dir = tempfile::tempdir().unwrap();
    let (addr, log) = spawn_scripted_responder_with(|addr| {
        vec![
            route("POST", UPLOAD, ticket(addr, "fk-new"), None),
            route("POST", "/s3", S3_OK, None),
            route(
                "PATCH",
                "/api/v1/library/custom-apps/42",
                reply("200 OK", r#"{"id":"42","name":"Demo 1.2.3"}"#),
                None,
            ),
        ]
    });
    let a = file_artifact(dir.path(), "demo.pkg", ArtifactKind::MacOsPackage, b"pkg");
    let mut cfg = base_cfg(&format!("http://{addr}"));
    cfg.library_item_id = Some("42".to_string());
    cfg.name = Some("Demo {{ Version }}".to_string());
    cfg.preinstall_script = Some(String::new());
    cfg.active = Some(true);
    cfg.restart = Some(false);
    let (mut ctx, _) = ctx_with(cfg, vec![a]);

    run(&mut ctx).expect("the update succeeds");

    let patch = calls(&log, "PATCH", "/api/v1/library/custom-apps/42");
    assert_eq!(
        form(&patch[0].body),
        vec![
            ("file_key".to_string(), "fk-new".to_string()),
            ("name".to_string(), "Demo 1.2.3".to_string()),
            ("preinstall_script".to_string(), String::new()),
            ("active".to_string(), "true".to_string()),
            ("restart".to_string(), "false".to_string()),
        ]
    );
}

#[test]
fn two_artifacts_in_create_mode_upload_and_create_each() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let dir = tempfile::tempdir().unwrap();
    let (addr, log) = spawn_scripted_responder_with(|addr| {
        vec![
            route("GET", APPS, reply("200 OK", EMPTY_LIST), None),
            route("POST", UPLOAD, ticket(addr, "fk-1"), None),
            route("POST", "/s3", S3_OK, None),
            route(
                "POST",
                APPS,
                reply("201 Created", r#"{"id":"i1"}"#),
                Some(1),
            ),
            route(
                "POST",
                APPS,
                reply("201 Created", r#"{"id":"i2"}"#),
                Some(1),
            ),
        ]
    });
    let a = file_artifact(dir.path(), "a.pkg", ArtifactKind::MacOsPackage, b"a");
    let b = file_artifact(dir.path(), "b.dmg", ArtifactKind::DiskImage, b"b");
    let mut cfg = base_cfg(&format!("http://{addr}"));
    cfg.name = Some("{{ ArtifactName }}".to_string());
    let (mut ctx, capture) = ctx_with(cfg, vec![a, b]);

    let evidence = run(&mut ctx).expect("both creates succeed");

    assert_eq!(calls(&log, "POST", UPLOAD).len(), 2);
    assert_eq!(calls(&log, "POST", "/s3").len(), 2);
    assert_eq!(calls(&log, "POST", APPS).len(), 2);
    let mut ids: Vec<String> = targets(&evidence)
        .into_iter()
        .map(|t| t.library_item_id)
        .collect();
    ids.sort();
    assert_eq!(ids, ["i1", "i2"]);
    assert!(has_message(&capture, "created 2 Custom Apps on Iru"));
}

#[test]
fn a_library_item_id_with_two_artifacts_is_refused_before_any_call() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let dir = tempfile::tempdir().unwrap();
    let (addr, log) = spawn_scripted_responder_with(create_routes);
    let a = file_artifact(dir.path(), "a.pkg", ArtifactKind::MacOsPackage, b"a");
    let b = file_artifact(dir.path(), "b.pkg", ArtifactKind::MacOsPackage, b"b");
    let mut cfg = base_cfg(&format!("http://{addr}"));
    cfg.library_item_id = Some("42".to_string());
    let (mut ctx, _) = ctx_with(cfg, vec![a, b]);

    assert_eq!(
        err_text(run(&mut ctx)),
        "library_item_id is set, but 2 artifacts matched: a Custom App holds a single file, so use iru.ids to select one artifact, or build a universal binary"
    );
    assert!(requests(&log).is_empty());
}

// ---------------------------------------------------------------------------
// Selection and validation
// ---------------------------------------------------------------------------

/// Run with `artifacts` against a responder and return the skip line, the
/// outcome and the requests made.
fn run_expecting_skip(cfg_edit: impl FnOnce(&mut IruConfig), artifacts: Vec<Artifact>) -> String {
    // Every caller holds the env lock, which is not reentrant.
    let _offline = anodizer_core::test_helpers::network_guard::offline_process();
    let (addr, log) = spawn_scripted_responder_with(create_routes);
    let mut cfg = base_cfg(&format!("http://{addr}"));
    cfg_edit(&mut cfg);
    let (mut ctx, capture) = ctx_with(cfg, artifacts);
    let evidence = run(&mut ctx).expect("a skip is not an error");
    assert!(targets(&evidence).is_empty());
    assert!(matches!(
        ctx.take_pending_outcome(),
        Some(PublisherOutcome::Skipped(SkipReason::NotApplicable))
    ));
    assert!(requests(&log).is_empty(), "a skip makes no request");
    messages(&capture)
        .into_iter()
        .find(|m| m.starts_with("skipped iru"))
        .expect("a skip line")
}

#[test]
fn a_non_darwin_artifact_is_ignored() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let dir = tempfile::tempdir().unwrap();
    let (addr, log) = spawn_scripted_responder_with(create_routes);
    let mac = file_artifact(dir.path(), "demo.pkg", ArtifactKind::MacOsPackage, b"m");
    let linux_path = dir.path().join("demo.zip");
    std::fs::write(&linux_path, b"l").unwrap();
    let linux = artifact(
        linux_path,
        "demo.zip",
        ArtifactKind::Archive,
        Some("x86_64-unknown-linux-gnu"),
        "demo",
    );
    let (mut ctx, _) = ctx_with(base_cfg(&format!("http://{addr}")), vec![mac, linux]);
    run(&mut ctx).expect("the darwin artifact is published");
    let init = calls(&log, "POST", UPLOAD);
    assert_eq!(init.len(), 1);
    assert!(init[0].body.contains("demo.pkg"));
}

#[test]
fn only_non_darwin_artifacts_skip_with_the_macos_text() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("demo.zip");
    std::fs::write(&path, b"l").unwrap();
    let linux = artifact(
        path,
        "demo.zip",
        ArtifactKind::Archive,
        Some("x86_64-unknown-linux-gnu"),
        "demo",
    );
    assert_eq!(
        run_expecting_skip(|_| {}, vec![linux]),
        "skipped iru — no macOS artifacts found matching the given filters"
    );
}

#[test]
fn nothing_selected_skips_with_the_no_artifacts_text() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    assert_eq!(
        run_expecting_skip(|_| {}, Vec::new()),
        "skipped iru — no artifacts found matching the given filters"
    );
    let dir = tempfile::tempdir().unwrap();
    let mut a = file_artifact(dir.path(), "demo.pkg", ArtifactKind::MacOsPackage, b"m");
    a.metadata.insert("id".to_string(), "pkg".to_string());
    assert_eq!(
        run_expecting_skip(|c| c.ids = Some(vec!["other".to_string()]), vec![a]),
        "skipped iru — no artifacts found matching the given filters"
    );
}

#[test]
fn disk_images_packages_universal_binaries_archives_and_binaries_are_selected() {
    let dir = Path::new("/nonexistent");
    let kinds = [
        (ArtifactKind::DiskImage, "a.dmg"),
        (ArtifactKind::MacOsPackage, "a.pkg"),
        (ArtifactKind::UniversalBinary, "a.zip"),
        (ArtifactKind::Archive, "b.zip"),
        (ArtifactKind::UploadableBinary, "c.zip"),
        (ArtifactKind::Checksum, "checksums.txt"),
        (ArtifactKind::LinuxPackage, "a.deb"),
    ];
    let artifacts = kinds
        .iter()
        .map(|(k, n)| artifact(dir.join(n), n, *k, Some(DARWIN), "demo"))
        .collect();
    let (ctx, _) = ctx_with(base_cfg("http://iru.invalid"), artifacts);
    let Ok(selected) = select(&ctx, &ctx.config.iru) else {
        panic!("the Custom App kinds are selected");
    };
    let mut names: Vec<&str> = selected.iter().map(|a| a.name.as_str()).collect();
    names.sort();
    assert_eq!(names, ["a.dmg", "a.pkg", "a.zip", "b.zip", "c.zip"]);
}

/// Run a create or update that must fail before step 1, returning the error.
fn run_expecting_config_error(
    file: &str,
    kind: ArtifactKind,
    cfg_edit: impl FnOnce(&mut IruConfig),
) -> String {
    // Every caller holds the env lock, which is not reentrant.
    let _offline = anodizer_core::test_helpers::network_guard::offline_process();
    let dir = tempfile::tempdir().unwrap();
    let (addr, log) = spawn_scripted_responder_with(create_routes);
    let a = file_artifact(dir.path(), file, kind, b"x");
    let mut cfg = base_cfg(&format!("http://{addr}"));
    cfg_edit(&mut cfg);
    let (mut ctx, _) = ctx_with(cfg, vec![a]);
    let text = err_text(run(&mut ctx));
    assert!(
        calls(&log, "POST", UPLOAD).is_empty(),
        "no upload starts: {text}"
    );
    text
}

#[test]
fn the_field_rules_are_checked_on_create_against_the_derived_install_type() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    assert_eq!(
        run_expecting_config_error("demo.zip", ArtifactKind::Archive, |_| {}),
        "install_type is zip, but unzip_location is not set"
    );
    assert_eq!(
        run_expecting_config_error("demo.pkg", ArtifactKind::MacOsPackage, |c| {
            c.unzip_location = Some("/Applications".to_string());
        }),
        "unzip_location is set, but install_type is package instead of zip"
    );
    assert_eq!(
        run_expecting_config_error("demo.pkg", ArtifactKind::MacOsPackage, |c| {
            c.show_in_self_service = Some(true);
        }),
        "show_in_self_service is enabled, but self_service_category_id is not set"
    );
}

#[test]
fn on_update_only_a_conflict_inside_the_config_is_refused() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    assert_eq!(
        run_expecting_config_error("demo.pkg", ArtifactKind::MacOsPackage, |c| {
            c.library_item_id = Some("42".to_string());
            c.install_type = Some(IruInstallType::Package);
            c.unzip_location = Some("/Applications".to_string());
        }),
        "unzip_location is set, but install_type is package instead of zip"
    );

    // The companion field (unzip_location) is already on the remote item.
    let dir = tempfile::tempdir().unwrap();
    let (addr, log) = spawn_scripted_responder_with(|addr| {
        vec![
            route("POST", UPLOAD, ticket(addr, "fk-new"), None),
            route("POST", "/s3", S3_OK, None),
            route(
                "PATCH",
                "/api/v1/library/custom-apps/42",
                reply("200 OK", r#"{"id":"42"}"#),
                None,
            ),
        ]
    });
    let a = file_artifact(dir.path(), "demo.zip", ArtifactKind::Archive, b"z");
    let mut cfg = base_cfg(&format!("http://{addr}"));
    cfg.library_item_id = Some("42".to_string());
    cfg.install_type = Some(IruInstallType::Zip);
    let (mut ctx, _) = ctx_with(cfg, vec![a]);
    run(&mut ctx).expect("the update passes without unzip_location");
    assert_eq!(
        calls(&log, "PATCH", "/api/v1/library/custom-apps/42").len(),
        1
    );
}

#[test]
fn a_block_whose_check_waits_for_the_gate_is_refused_at_run_time_before_any_request() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    for gate in [
        (|c: &mut IruConfig| c.skip = Some(StringOrBool::String("{{ Env.OFF }}".to_string())))
            as fn(&mut IruConfig),
        |c: &mut IruConfig| c.if_condition = Some("{{ Env.ON }}".to_string()),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (addr, log) = spawn_scripted_responder_with(create_routes);
        let a = file_artifact(dir.path(), "demo.pkg", ArtifactKind::MacOsPackage, b"x");
        let mut cfg = base_cfg(&format!("http://{addr}"));
        cfg.library_item_id = Some("42".to_string());
        cfg.install_type = Some(IruInstallType::Package);
        cfg.unzip_location = Some("/Applications".to_string());
        gate(&mut cfg);
        let (mut ctx, _) = ctx_with_env(
            cfg,
            vec![a],
            &[("IRU_API_TOKEN", "tok"), ("OFF", "false"), ("ON", "true")],
            false,
        );
        anodizer_core::config::validate_iru_config(&ctx.config)
            .expect("the load-time check waits for the gate");
        assert_eq!(
            err_text(run(&mut ctx)),
            "unzip_location is set, but install_type is package instead of zip"
        );
        assert!(requests(&log).is_empty(), "no request reaches Iru");
    }
}

#[test]
fn an_artifact_of_another_type_or_no_custom_app_type_is_refused() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    assert_eq!(
        run_expecting_config_error("demo.dmg", ArtifactKind::DiskImage, |c| {
            c.install_type = Some(IruInstallType::Package);
        }),
        "artifact \"demo.dmg\" is not compatible with install_type package: use iru.ids to select only .pkg artifacts"
    );
    assert_eq!(
        run_expecting_config_error("demo.tar.gz", ArtifactKind::Archive, |c| {
            c.library_item_id = Some("42".to_string());
        }),
        "artifact \"demo.tar.gz\" is not a Custom App file: use iru.ids to select only .dmg, .pkg, .zip artifacts"
    );
}

#[test]
fn skip_and_if_gates_skip_without_a_call() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let dir = tempfile::tempdir().unwrap();
    let a = file_artifact(dir.path(), "demo.pkg", ArtifactKind::MacOsPackage, b"m");
    assert_eq!(
        run_expecting_skip(|c| c.skip = Some(StringOrBool::Bool(true)), vec![a.clone()]),
        "skipped iru — iru.skip is set"
    );
    assert_eq!(
        run_expecting_skip(|c| c.if_condition = Some("false".to_string()), vec![a]),
        "skipped iru — `if` condition evaluated falsy"
    );
}

#[test]
fn an_unset_url_is_not_configured() {
    let (mut ctx, capture) = ctx_with(IruConfig::default(), Vec::new());
    run(&mut ctx).expect("an unset url is not an error");
    assert!(matches!(
        ctx.take_pending_outcome(),
        Some(PublisherOutcome::Skipped(SkipReason::NotConfigured))
    ));
    assert!(has_message(&capture, "skipped iru — iru.url is not set"));
}

type ConfigCase = (&'static str, fn(&mut IruConfig), &'static str);

#[test]
fn a_template_that_does_not_render_or_renders_empty_is_reported() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let cases: [ConfigCase; 6] = [
        (
            "skip",
            |c| c.skip = Some(StringOrBool::String("{{ nope(".to_string())),
            "could not evaluate iru.skip",
        ),
        (
            "url",
            |c| c.url = Some("http://{{ nope(".to_string()),
            "could not apply templates",
        ),
        (
            "name",
            |c| c.name = Some("{{ nope(".to_string()),
            "could not apply templates to iru.name",
        ),
        (
            "library_item_id",
            |c| c.library_item_id = Some("{{ nope(".to_string()),
            "could not apply templates",
        ),
        (
            "empty url",
            |c| c.url = Some("{{ \"\" }}".to_string()),
            "url templated to an empty string",
        ),
        (
            "empty library_item_id",
            |c| c.library_item_id = Some("{{ \"\" }}".to_string()),
            "library_item_id templated to an empty string",
        ),
    ];
    for (label, edit, expected) in cases {
        let text = run_expecting_config_error("demo.pkg", ArtifactKind::MacOsPackage, edit);
        assert!(text.starts_with(expected), "{label}: {text}");
    }
}

// ---------------------------------------------------------------------------
// Token
// ---------------------------------------------------------------------------

#[test]
fn a_missing_or_blank_token_is_refused_with_both_sources_named() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    for env in [&[][..], &[("IRU_API_TOKEN", "   ")][..]] {
        let dir = tempfile::tempdir().unwrap();
        let (addr, log) = spawn_scripted_responder_with(create_routes);
        let a = file_artifact(dir.path(), "demo.pkg", ArtifactKind::MacOsPackage, b"m");
        let (mut ctx, _) = ctx_with_env(base_cfg(&format!("http://{addr}")), vec![a], env, false);
        assert_eq!(
            err_text(run(&mut ctx)),
            "missing API token: set iru.api_token or the $IRU_API_TOKEN environment variable"
        );
        assert!(requests(&log).is_empty());
    }
}

#[test]
fn the_config_token_comes_before_the_variable_and_is_trimmed() {
    let mut cfg = base_cfg("http://iru.invalid");
    cfg.api_token = Some("{{ Env.CFG_TOKEN }}\n".to_string());
    let (ctx, _) = ctx_with_env(
        cfg.clone(),
        Vec::new(),
        &[("CFG_TOKEN", "from-config"), ("IRU_API_TOKEN", "from-env")],
        false,
    );
    assert_eq!(
        resolve_token(&ctx, &cfg).unwrap(),
        Some(("from-config".to_string(), "iru.api_token"))
    );

    let (ctx, _) = ctx_with_env(
        cfg.clone(),
        Vec::new(),
        &[("CFG_TOKEN", " "), ("IRU_API_TOKEN", " from-env\n")],
        false,
    );
    assert_eq!(
        resolve_token(&ctx, &cfg).unwrap(),
        Some(("from-env".to_string(), "IRU_API_TOKEN")),
        "a field that renders blank falls through to the variable"
    );
}

#[test]
fn a_config_token_authenticates_every_call_and_is_recorded_by_field() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let dir = tempfile::tempdir().unwrap();
    let (addr, log) = spawn_scripted_responder_with(create_routes);
    let a = file_artifact(dir.path(), "demo.pkg", ArtifactKind::MacOsPackage, b"m");
    let mut cfg = base_cfg(&format!("http://{addr}"));
    cfg.api_token = Some("{{ Env.CFG_TOKEN }}".to_string());
    let (mut ctx, _) = ctx_with_env(
        cfg,
        vec![a],
        &[("CFG_TOKEN", "from-config"), ("IRU_API_TOKEN", "from-env")],
        false,
    );
    let evidence = run(&mut ctx).unwrap();
    for r in requests(&log).iter().filter(|r| r.path != "/s3") {
        assert_eq!(r.header("authorization"), Some("Bearer from-config"));
    }
    assert_eq!(targets(&evidence)[0].api_token_env_var, "iru.api_token");
}

// ---------------------------------------------------------------------------
// Failure per step, with failed-row evidence
// ---------------------------------------------------------------------------

/// Run one pkg create against `routes` and return the error, the requests
/// and the evidence kept for the Failed row.
fn run_failing(
    routes: impl FnOnce(std::net::SocketAddr) -> Vec<ScriptedRoute>,
    cfg_edit: impl FnOnce(&mut IruConfig),
) -> (String, Requests, Option<PublishEvidence>) {
    // Every caller holds the env lock, which is not reentrant.
    let _offline = anodizer_core::test_helpers::network_guard::offline_process();
    let dir = tempfile::tempdir().unwrap();
    let (addr, log) = spawn_scripted_responder_with(routes);
    let a = file_artifact(dir.path(), "demo.pkg", ArtifactKind::MacOsPackage, b"m");
    let mut cfg = base_cfg(&format!("http://{addr}"));
    cfg_edit(&mut cfg);
    let (mut ctx, _) = ctx_with(cfg, vec![a]);
    let text = err_text(run(&mut ctx));
    (text, log, ctx.take_pending_evidence())
}

#[test]
fn a_failed_upload_init_stops_before_the_upload() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (text, log, kept) = run_failing(
        |_| {
            vec![route(
                "POST",
                UPLOAD,
                reply("400 Bad Request", "bad name"),
                None,
            )]
        },
        |_| {},
    );
    assert_eq!(
        text,
        "could not initialize upload: got status code 400: bad name"
    );
    assert!(calls(&log, "POST", "/s3").is_empty());
    assert!(calls(&log, "POST", APPS).is_empty());
    assert!(kept.is_none(), "nothing was saved");

    let (text, log, _) = run_failing(
        |_| {
            vec![route(
                "POST",
                UPLOAD,
                reply("200 OK", r#"{"post_url":"","file_key":"fk"}"#),
                None,
            )]
        },
        |_| {},
    );
    assert_eq!(
        text,
        "could not initialize upload: invalid upload response: missing post_url or file_key"
    );
    assert!(calls(&log, "POST", "/s3").is_empty());
}

#[test]
fn a_failed_s3_upload_stops_before_the_save() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (text, log, kept) = run_failing(
        |addr| {
            vec![
                route("POST", UPLOAD, ticket(addr, "fk"), None),
                route("POST", "/s3", reply("403 Forbidden", "AccessDenied"), None),
            ]
        },
        |_| {},
    );
    assert_eq!(
        text,
        "could not upload file: got status code 403: AccessDenied"
    );
    assert!(calls(&log, "POST", APPS).is_empty());
    assert!(kept.is_none());
}

#[test]
fn a_rejected_create_or_update_names_the_save() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (text, _, kept) = run_failing(
        |addr| {
            vec![
                route("POST", UPLOAD, ticket(addr, "fk"), None),
                route("POST", "/s3", S3_OK, None),
                route("POST", APPS, reply("403 Forbidden", "no permission"), None),
            ]
        },
        |_| {},
    );
    assert_eq!(
        text,
        "could not save custom app: got status code 403: no permission"
    );
    assert!(kept.is_none());

    let (text, _, _) = run_failing(
        |addr| {
            vec![
                route("POST", UPLOAD, ticket(addr, "fk"), None),
                route("POST", "/s3", S3_OK, None),
            ]
        },
        |c| c.library_item_id = Some("42".to_string()),
    );
    assert_eq!(
        text,
        "could not save custom app: got status code 404: no route"
    );
}

#[test]
fn a_second_artifact_failing_keeps_the_first_for_the_failed_row() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let dir = tempfile::tempdir().unwrap();
    let (addr, _) = spawn_scripted_responder_with(|addr| {
        vec![
            route("GET", APPS, reply("200 OK", EMPTY_LIST), None),
            route("POST", UPLOAD, ticket(addr, "fk"), None),
            route("POST", "/s3", S3_OK, None),
            route(
                "POST",
                APPS,
                reply("201 Created", r#"{"id":"i1"}"#),
                Some(1),
            ),
            route("POST", APPS, reply("403 Forbidden", "quota"), None),
        ]
    });
    let a = file_artifact(dir.path(), "a.pkg", ArtifactKind::MacOsPackage, b"a");
    let b = file_artifact(dir.path(), "b.pkg", ArtifactKind::MacOsPackage, b"b");
    let mut cfg = base_cfg(&format!("http://{addr}"));
    cfg.name = Some("{{ ArtifactName }}".to_string());
    let (mut ctx, _) = ctx_with(cfg, vec![a, b]);

    assert_eq!(
        err_text(run(&mut ctx)),
        "could not save custom app: got status code 403: quota"
    );
    let kept = ctx
        .take_pending_evidence()
        .expect("the first create is kept");
    let t = targets(&kept);
    assert_eq!(t.len(), 1);
    assert_eq!(t[0].library_item_id, "i1");
    assert_eq!(t[0].mode, IruMode::Created);
}

#[test]
fn a_create_retries_only_503_and_429() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let dir = tempfile::tempdir().unwrap();
    let (addr, log) = spawn_scripted_responder_with(|addr| {
        vec![
            route("GET", APPS, reply("200 OK", EMPTY_LIST), None),
            route("POST", UPLOAD, ticket(addr, "fk"), None),
            route("POST", "/s3", S3_OK, None),
            route(
                "POST",
                APPS,
                reply("503 Service Unavailable", "processing"),
                Some(2),
            ),
            route("POST", APPS, reply("201 Created", r#"{"id":"i1"}"#), None),
        ]
    });
    let a = file_artifact(dir.path(), "demo.pkg", ArtifactKind::MacOsPackage, b"m");
    let (mut ctx, _) = ctx_with(base_cfg(&format!("http://{addr}")), vec![a]);
    run(&mut ctx).expect("the third create succeeds");
    assert_eq!(calls(&log, "POST", APPS).len(), 3);

    let (text, log, _) = run_failing(
        |addr| {
            vec![
                route("POST", UPLOAD, ticket(addr, "fk"), None),
                route("POST", "/s3", S3_OK, None),
                route("POST", APPS, reply("502 Bad Gateway", "gateway"), None),
            ]
        },
        |_| {},
    );
    assert_eq!(
        text,
        "could not save custom app: got status code 502: gateway"
    );
    assert_eq!(
        calls(&log, "POST", APPS).len(),
        1,
        "a create that may have reached Iru is not repeated"
    );
}

#[test]
fn the_upload_init_and_an_update_retry_a_502_and_a_429() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let dir = tempfile::tempdir().unwrap();
    let rate_limited =
        "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 4\r\n\r\nslow";
    let (addr, log) = spawn_scripted_responder_with(move |addr| {
        vec![
            route("POST", UPLOAD, reply("502 Bad Gateway", "x"), Some(1)),
            route("POST", UPLOAD, ticket(addr, "fk"), None),
            route("POST", "/s3", S3_OK, None),
            route(
                "PATCH",
                "/api/v1/library/custom-apps/42",
                rate_limited,
                Some(1),
            ),
            route(
                "PATCH",
                "/api/v1/library/custom-apps/42",
                reply("502 Bad Gateway", "x"),
                Some(1),
            ),
            route(
                "PATCH",
                "/api/v1/library/custom-apps/42",
                reply("200 OK", r#"{"id":"42"}"#),
                None,
            ),
        ]
    });
    let a = file_artifact(dir.path(), "demo.pkg", ArtifactKind::MacOsPackage, b"m");
    let mut cfg = base_cfg(&format!("http://{addr}"));
    cfg.library_item_id = Some("42".to_string());
    let (mut ctx, _) = ctx_with(cfg, vec![a]);
    run(&mut ctx).expect("the retries succeed");
    assert_eq!(calls(&log, "POST", UPLOAD).len(), 2);
    assert_eq!(
        calls(&log, "PATCH", "/api/v1/library/custom-apps/42").len(),
        3
    );
}

#[test]
fn a_missing_file_fails_before_any_upload() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, log) = spawn_scripted_responder_with(create_routes);
    let a = artifact(
        PathBuf::from("/nonexistent/iru/demo.pkg"),
        "demo.pkg",
        ArtifactKind::MacOsPackage,
        Some(DARWIN),
        "demo",
    );
    let (mut ctx, _) = ctx_with(base_cfg(&format!("http://{addr}")), vec![a]);
    let text = err_text(run(&mut ctx));
    assert!(
        text.starts_with("could not read /nonexistent/iru/demo.pkg"),
        "{text}"
    );
    assert!(requests(&log).is_empty());
}

#[test]
fn an_unreachable_server_fails_the_upload_init() {
    let dir = tempfile::tempdir().unwrap();
    let addr = anodizer_core::test_helpers::refusing_addr::refusing_addr();
    let a = file_artifact(dir.path(), "demo.pkg", ArtifactKind::MacOsPackage, b"m");
    let (mut ctx, _) = ctx_with(base_cfg(&format!("http://{addr}")), vec![a]);
    let text = err_text(run(&mut ctx));
    assert!(text.starts_with("could not initialize upload: "), "{text}");
}

// ---------------------------------------------------------------------------
// Reconcile and re-run
// ---------------------------------------------------------------------------

fn sha_of(bytes: &[u8]) -> String {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f");
    std::fs::write(&path, bytes).unwrap();
    anodizer_core::hashing::sha256_file(&path).unwrap()
}

fn reconcile_update(item: &'static str) -> ReconcileState {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let dir = tempfile::tempdir().unwrap();
    let (addr, _) = spawn_scripted_responder_with(move |_| {
        vec![route(
            "GET",
            "/api/v1/library/custom-apps/42",
            reply("200 OK", item),
            None,
        )]
    });
    let a = file_artifact(dir.path(), "demo.pkg", ArtifactKind::MacOsPackage, b"same");
    let mut cfg = base_cfg(&format!("http://{addr}"));
    cfg.library_item_id = Some("42".to_string());
    let (mut ctx, _) = ctx_with(cfg, vec![a]);
    IruPublisher::new().reconcile(&mut ctx).unwrap()
}

#[test]
fn reconcile_in_update_mode_compares_the_item_sha256() {
    let same = leak(format!(
        r#"{{"id":"42","name":"demo","sha256":"{}"}}"#,
        sha_of(b"same").to_uppercase()
    ));
    assert!(matches!(
        reconcile_update(same),
        ReconcileState::Complete { note } if note == "Iru already holds demo (42)"
    ));
    let other = leak(format!(
        r#"{{"id":"42","name":"demo","sha256":"{}"}}"#,
        sha_of(b"other")
    ));
    assert!(matches!(reconcile_update(other), ReconcileState::Absent));
    assert!(matches!(
        reconcile_update(r#"{"id":"42","name":"demo"}"#),
        ReconcileState::Unknown { reason } if reason.contains("no sha256")
    ));
}

#[test]
fn reconcile_in_create_mode_reads_every_page_and_matches_name_and_sha256() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let dir = tempfile::tempdir().unwrap();
    let sha = sha_of(b"a");
    let (addr, log) = spawn_scripted_responder_with(move |addr| {
        let page1 = format!(
            r#"{{"results":[{{"id":"9","name":"other"}}],"next":"http://{addr}{APPS}?page=2"}}"#
        );
        let page2 =
            format!(r#"{{"results":[{{"id":"1","name":"a.pkg","sha256":"{sha}"}}],"next":null}}"#);
        vec![
            route("GET", APPS, reply("200 OK", &page1), None),
            route(
                "GET",
                leak(format!("{APPS}?page=2")),
                reply("200 OK", &page2),
                None,
            ),
        ]
    });
    let a = file_artifact(dir.path(), "a.pkg", ArtifactKind::MacOsPackage, b"a");
    let mut cfg = base_cfg(&format!("http://{addr}"));
    cfg.name = Some("{{ ArtifactName }}".to_string());
    let (mut ctx, _) = ctx_with(cfg, vec![a]);
    assert!(matches!(
        IruPublisher::new().reconcile(&mut ctx).unwrap(),
        ReconcileState::Complete { note } if note == "Iru already holds a.pkg (1)"
    ));
    assert_eq!(requests(&log).len(), 2);
}

#[test]
fn a_partial_match_reconciles_absent_and_the_run_uploads_only_the_rest() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let dir = tempfile::tempdir().unwrap();
    let sha = sha_of(b"a");
    let (addr, log) = spawn_scripted_responder_with(move |addr| {
        let listing =
            format!(r#"{{"results":[{{"id":"1","name":"a.pkg","sha256":"{sha}"}}],"next":null}}"#);
        vec![
            route("GET", APPS, reply("200 OK", &listing), None),
            route("POST", UPLOAD, ticket(addr, "fk"), None),
            route("POST", "/s3", S3_OK, None),
            route("POST", APPS, reply("201 Created", r#"{"id":"2"}"#), None),
        ]
    });
    let a = file_artifact(dir.path(), "a.pkg", ArtifactKind::MacOsPackage, b"a");
    let b = file_artifact(dir.path(), "b.pkg", ArtifactKind::MacOsPackage, b"b");
    let mut cfg = base_cfg(&format!("http://{addr}"));
    cfg.name = Some("{{ ArtifactName }}".to_string());
    let (mut ctx, capture) = ctx_with(cfg, vec![a, b]);

    assert!(matches!(
        IruPublisher::new().reconcile(&mut ctx).unwrap(),
        ReconcileState::Absent
    ));

    let evidence = run(&mut ctx).expect("the missing artifact is uploaded");
    let init = calls(&log, "POST", UPLOAD);
    assert_eq!(init.len(), 1);
    assert!(init[0].body.contains("b.pkg"));
    let mut modes: Vec<(String, IruMode)> = targets(&evidence)
        .into_iter()
        .map(|t| (t.name, t.mode))
        .collect();
    modes.sort_by(|x, y| x.0.cmp(&y.0));
    assert_eq!(
        modes,
        [
            ("a.pkg".to_string(), IruMode::Existing),
            ("b.pkg".to_string(), IruMode::Created)
        ]
    );
    assert!(has_message(&capture, "Custom App a.pkg already on Iru (1)"));
}

#[test]
fn a_rejected_token_reconciles_unknown() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let dir = tempfile::tempdir().unwrap();
    let (addr, _) = spawn_scripted_responder_with(|_| {
        vec![route(
            "GET",
            APPS,
            reply("401 Unauthorized", "bad token"),
            None,
        )]
    });
    let a = file_artifact(dir.path(), "demo.pkg", ArtifactKind::MacOsPackage, b"m");
    let (mut ctx, _) = ctx_with(base_cfg(&format!("http://{addr}")), vec![a]);
    assert!(matches!(
        IruPublisher::new().reconcile(&mut ctx).unwrap(),
        ReconcileState::Unknown { reason } if reason.contains("401")
    ));
}

// ---------------------------------------------------------------------------
// Rollback
// ---------------------------------------------------------------------------

fn snapshot(base: &str, id: &str, mode: IruMode) -> IruTargetSnapshot {
    IruTargetSnapshot {
        target: format!("demo ({id})"),
        url: base.to_string(),
        url_carries_secret: false,
        library_item_id: id.to_string(),
        name: "demo".to_string(),
        artifact: "demo.pkg".to_string(),
        sha256: "00".to_string(),
        mode,
        previous_file_key: None,
        previous_name: None,
        api_token_env_var: "IRU_API_TOKEN".to_string(),
    }
}

fn evidence_of(targets: Vec<IruTargetSnapshot>) -> PublishEvidence {
    let mut e = PublishEvidence::new("iru");
    e.extra = PublishEvidenceExtra::Iru(IruExtra {
        iru_targets: targets,
    });
    e
}

/// Roll `evidence` back against scripted routes. `left` is the Custom App
/// the rollback must report left in place, or `None` when it must succeed.
fn rollback(
    cfg: IruConfig,
    evidence: &PublishEvidence,
    routes: impl FnOnce(std::net::SocketAddr) -> Vec<ScriptedRoute>,
    left: Option<&str>,
) -> (Requests, LogCapture, String) {
    // Every caller holds the env lock, which is not reentrant.
    let _offline = anodizer_core::test_helpers::network_guard::offline_process();
    let (addr, log) = spawn_scripted_responder_with(routes);
    let base = format!("http://{addr}");
    let mut evidence = evidence.clone();
    if let PublishEvidenceExtra::Iru(x) = &mut evidence.extra {
        for t in &mut x.iru_targets {
            t.url = base.clone();
        }
    }
    let (mut ctx, capture) = ctx_with(cfg, Vec::new());
    let result = IruPublisher::new().rollback(&mut ctx, &evidence);
    match left {
        None => result.expect("nothing is left in place, so the rollback succeeds"),
        Some(item) => {
            let err = format!(
                "{:#}",
                result.expect_err("a Custom App left in place fails the row")
            );
            assert!(
                err.starts_with(&format!("iru rollback left 1 target in place: {item}; ")),
                "{err}"
            );
        }
    }
    (log, capture, base)
}

/// A record written before `url_carries_secret` existed is read as carrying
/// one, so its rollback names the Iru API by its origin only.
#[test]
fn an_old_record_without_the_flag_is_rolled_back_naming_only_the_origin() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let mut json = serde_json::to_value(snapshot("", "i1", IruMode::Created)).unwrap();
    json.as_object_mut().unwrap().remove("url_carries_secret");
    let old: IruTargetSnapshot = serde_json::from_value(json).expect("an old record decodes");
    assert!(old.url_carries_secret);
    assert!(IruTargetSnapshot::default().url_carries_secret);
    let (addr, log) = spawn_scripted_responder_with(|_| {
        vec![route(
            "DELETE",
            "/t-S3CRETpath42/api/v1/library/custom-apps/i1",
            "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n",
            None,
        )]
    });
    let mut old = old;
    old.url = format!("http://{addr}/t-S3CRETpath42");
    let (mut ctx, capture) = ctx_with(base_cfg("http://iru.invalid"), Vec::new());
    IruPublisher::new()
        .rollback(&mut ctx, &evidence_of(vec![old]))
        .expect("a rollback reports by warning");
    assert_eq!(
        calls(
            &log,
            "DELETE",
            "/t-S3CRETpath42/api/v1/library/custom-apps/i1"
        )
        .len(),
        1
    );
    let lines = messages(&capture);
    assert!(
        lines.iter().all(|m| !m.contains("S3CRETpath42")),
        "{lines:?}"
    );
    assert!(
        has_message(
            &capture,
            &format!("deleted Custom App demo (i1) from Iru http://{addr}")
        ),
        "{lines:?}"
    );
}

/// A delete that answers 404 counts as already gone only when the same
/// token lists the library and the item is not in it: a listing that still
/// holds it leaves it in place, and a listing the token cannot read cannot
/// tell an absent item from one the token cannot see.
#[test]
fn rollback_reads_a_404_as_gone_only_when_the_library_listing_leaves_it_out() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let evidence = evidence_of(vec![
        snapshot("", "i1", IruMode::Created),
        snapshot("", "i2", IruMode::Created),
    ]);
    let deleted = |listing: &'static str| {
        vec![
            route(
                "DELETE",
                "/api/v1/library/custom-apps/i1",
                "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n",
                None,
            ),
            route("GET", APPS, listing, None),
        ]
    };
    let (log, capture, base) = rollback(
        base_cfg("http://iru.invalid"),
        &evidence,
        |_| {
            deleted(reply(
                "200 OK",
                r#"{"results":[{"id":"i9","name":"other"}],"next":null}"#,
            ))
        },
        None,
    );
    assert_eq!(
        calls(&log, "DELETE", "/api/v1/library/custom-apps/i1").len(),
        1
    );
    assert_eq!(
        calls(&log, "DELETE", "/api/v1/library/custom-apps/i2").len(),
        1
    );
    assert_eq!(
        calls(&log, "GET", APPS).len(),
        1,
        "the 404 is checked against the listing"
    );
    assert!(has_message(
        &capture,
        &format!("deleted Custom App demo (i1) from Iru {base}")
    ));
    assert!(
        has_message(
            &capture,
            &format!(
                "Custom App demo (i2) is already gone from Iru {base}: the library no longer lists it"
            )
        ),
        "{:?}",
        messages(&capture)
    );
    assert!(has_message(
        &capture,
        "iru rollback complete: 2 Custom Apps undone, 0 Custom Apps left in place by design, 0 failures"
    ));

    let (_, capture, _) = rollback(
        base_cfg("http://iru.invalid"),
        &evidence,
        |_| {
            deleted(reply(
                "200 OK",
                r#"{"results":[{"id":"i2","name":"demo"}],"next":null}"#,
            ))
        },
        Some("Custom App demo (i2)"),
    );
    assert!(
        messages(&capture)
            .iter()
            .any(|m| m.contains("the delete answered 404, yet the library still lists it")),
        "{:?}",
        messages(&capture)
    );

    let (addr, _) = spawn_scripted_responder_with(|_| {
        deleted("HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
    });
    let mut evidence = evidence.clone();
    if let PublishEvidenceExtra::Iru(x) = &mut evidence.extra {
        for t in &mut x.iru_targets {
            t.url = format!("http://{addr}");
        }
    }
    let (mut ctx, capture) = ctx_with(base_cfg("http://iru.invalid"), Vec::new());
    let err = IruPublisher::new()
        .rollback(&mut ctx, &evidence)
        .expect_err("an unproven 404 fails the row");
    assert!(
        err.downcast_ref::<anodizer_core::AbsenceUnproven>()
            .is_some(),
        "{err:#}"
    );
    assert!(
        format!("{err:#}")
            .starts_with("iru rollback could not show 1 target absent: Custom App demo (i2)"),
        "{err:#}"
    );
    assert!(
        messages(&capture)
            .iter()
            .any(|m| m.contains("answered 404; cannot tell an absent target from one this credential cannot see: listing the library failed")),
        "{:?}",
        messages(&capture)
    );
    assert!(
        messages(&capture).iter().any(|m| m
            == "iru rollback complete: 1 Custom App undone, 0 Custom Apps left in place by design, 0 failures, 1 unproven"),
        "{:?}",
        messages(&capture)
    );
}

#[test]
fn rollback_points_an_updated_item_back_at_its_previous_file() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let mut t = snapshot("", "42", IruMode::Updated);
    t.previous_file_key = Some("fk-old".to_string());
    t.previous_name = Some("Old".to_string());
    let evidence = evidence_of(vec![t]);
    let (log, capture, base) = rollback(
        base_cfg("http://iru.invalid"),
        &evidence,
        |_| {
            vec![route(
                "PATCH",
                "/api/v1/library/custom-apps/42",
                reply("200 OK", r#"{"id":"42"}"#),
                None,
            )]
        },
        None,
    );
    let patch = calls(&log, "PATCH", "/api/v1/library/custom-apps/42");
    assert_eq!(patch.len(), 1);
    assert_eq!(patch[0].body, "file_key=fk-old&name=Old");
    assert_eq!(patch[0].header("authorization"), Some("Bearer tok"));
    assert!(has_message(
        &capture,
        &format!("restored Custom App demo (42) on Iru {base} to file key fk-old")
    ));
}

#[test]
fn a_rejected_restore_warns_with_the_item_the_key_and_the_fields_left_changed() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let mut t = snapshot("", "42", IruMode::Updated);
    t.previous_file_key = Some("fk-old".to_string());
    let evidence = evidence_of(vec![t]);
    let mut cfg = base_cfg("http://iru.invalid");
    cfg.active = Some(true);
    cfg.postinstall_script = Some("echo".to_string());
    let (_, capture, _) = rollback(
        cfg,
        &evidence,
        |_| {
            vec![route(
                "PATCH",
                "/api/v1/library/custom-apps/42",
                reply("400 Bad Request", "unknown file_key"),
                None,
            )]
        },
        Some("Custom App demo (42)"),
    );
    assert!(
        has_message(
            &capture,
            "could not restore Custom App demo (42) to file key fk-old: got status code 400: unknown file_key; it still holds the release's file; these fields also stay as the release set them: postinstall_script, active"
        ),
        "{:?}",
        messages(&capture)
    );
    assert!(has_message(
        &capture,
        "iru rollback complete: 0 Custom Apps undone, 0 Custom Apps left in place by design, 1 failure"
    ));
}

#[test]
fn rollback_leaves_an_existing_item_and_warns_on_empty_evidence() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let evidence = evidence_of(vec![snapshot("", "1", IruMode::Existing)]);
    let (log, capture, _) = rollback(
        base_cfg("http://iru.invalid"),
        &evidence,
        |_| Vec::new(),
        None,
    );
    assert!(requests(&log).is_empty());
    assert!(has_message(&capture, "was already on Iru; nothing to undo"));

    let (mut ctx, capture) = ctx_with(base_cfg("http://iru.invalid"), Vec::new());
    IruPublisher::new()
        .rollback(&mut ctx, &PublishEvidence::new("iru"))
        .unwrap();
    let expected = crate::publisher_helpers::rollback_empty_warning_msg(&ctx, "iru", "Custom Apps");
    assert!(has_message(&capture, &expected));
}

// ---------------------------------------------------------------------------
// Preflight
// ---------------------------------------------------------------------------

fn preflight(
    required: Option<bool>,
    library_item_id: Option<&str>,
    routes: impl FnOnce(std::net::SocketAddr) -> Vec<ScriptedRoute>,
) -> (PreflightCheck, Requests) {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, log) = spawn_scripted_responder_with(routes);
    let mut cfg = base_cfg(&format!("http://{addr}"));
    cfg.library_item_id = library_item_id.map(str::to_string);
    let (ctx, _) = ctx_with(cfg, Vec::new());
    let check = IruPublisher::with_overrides(required, None)
        .preflight(&ctx)
        .unwrap();
    (check, log)
}

#[test]
fn preflight_reads_the_library_with_the_token() {
    let (check, log) = preflight(None, None, |_| {
        vec![route(
            "GET",
            leak(format!("{APPS}?limit=1")),
            reply("200 OK", EMPTY_LIST),
            None,
        )]
    });
    assert!(matches!(check, PreflightCheck::Pass), "{check:?}");
    let r = requests(&log);
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].header("authorization"), Some("Bearer tok"));
}

#[test]
fn a_rejected_token_blocks_a_required_publisher_and_warns_otherwise() {
    let unauthorized = || {
        |_| {
            vec![route(
                "GET",
                leak(format!("{APPS}?limit=1")),
                reply("401 Unauthorized", "no"),
                None,
            )]
        }
    };
    let (check, _) = preflight(None, None, unauthorized());
    assert!(matches!(check, PreflightCheck::Blocker(_)), "{check:?}");
    let (check, _) = preflight(Some(false), None, unauthorized());
    assert!(matches!(check, PreflightCheck::Warning(_)), "{check:?}");
}

#[test]
fn a_missing_library_item_blocks_and_an_unreachable_host_warns() {
    let (check, log) = preflight(None, Some("42"), |_| Vec::new());
    let PreflightCheck::Blocker(text) = check else {
        panic!("a missing item blocks: {check:?}");
    };
    assert!(text.starts_with("preflight: iru: library item 42 not found at http://"));
    assert_eq!(requests(&log)[0].path, "/api/v1/library/custom-apps/42");

    let addr = anodizer_core::test_helpers::refusing_addr::refusing_addr();
    let (ctx, _) = ctx_with(base_cfg(&format!("http://{addr}")), Vec::new());
    let check = IruPublisher::new().preflight(&ctx).unwrap();
    assert!(
        matches!(check, PreflightCheck::Warning(ref w) if w.contains("unreachable")),
        "{check:?}"
    );
}

// ---------------------------------------------------------------------------
// Dry-run and snapshot
// ---------------------------------------------------------------------------

/// A dry run with `artifacts` and no token: the lines it prints and the
/// requests it made.
fn dry_run(
    cfg_edit: impl FnOnce(&mut IruConfig),
    artifacts: impl FnOnce(&Path) -> Vec<Artifact>,
    setup: impl FnOnce(&mut Context),
) -> (Vec<String>, Requests, String) {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let dir = tempfile::tempdir().unwrap();
    let (addr, log) = spawn_scripted_responder_with(create_routes);
    let base = format!("http://{addr}");
    let mut cfg = base_cfg(&base);
    cfg_edit(&mut cfg);
    let (mut ctx, capture) = ctx_with_env(cfg, artifacts(dir.path()), &[], true);
    setup(&mut ctx);
    run(&mut ctx).expect("a dry run succeeds without a token");
    assert!(matches!(
        ctx.take_pending_outcome(),
        Some(PublisherOutcome::Skipped(SkipReason::DryRun))
    ));
    let lines = messages(&capture)
        .into_iter()
        .filter(|m| m.starts_with("(dry-run)"))
        .collect();
    (lines, log, base)
}

#[test]
fn a_dry_run_prints_one_line_per_artifact_and_a_count_without_a_call() {
    let (lines, log, base) = dry_run(
        |_| {},
        |d| {
            vec![file_artifact(
                d,
                "demo.pkg",
                ArtifactKind::MacOsPackage,
                b"m",
            )]
        },
        |_| {},
    );
    assert!(requests(&log).is_empty());
    assert_eq!(
        lines,
        [
            format!("(dry-run) would upload demo.pkg to Iru {base} as Custom App demo (create)"),
            format!("(dry-run) would publish 1 Custom App to Iru {base}"),
        ]
    );

    let (lines, log, base) = dry_run(
        |c| {
            c.name = Some("{{ ArtifactName }}".to_string());
        },
        |d| {
            vec![
                file_artifact(d, "a.pkg", ArtifactKind::MacOsPackage, b"a"),
                file_artifact(d, "b.dmg", ArtifactKind::DiskImage, b"b"),
            ]
        },
        |_| {},
    );
    assert!(requests(&log).is_empty());
    assert_eq!(lines.len(), 3);
    assert_eq!(
        lines[2],
        format!("(dry-run) would publish 2 Custom Apps to Iru {base}")
    );

    let (lines, _, base) = dry_run(
        |c| c.library_item_id = Some("42".to_string()),
        |d| {
            vec![file_artifact(
                d,
                "demo.pkg",
                ArtifactKind::MacOsPackage,
                b"m",
            )]
        },
        |_| {},
    );
    assert_eq!(
        lines[0],
        format!("(dry-run) would upload demo.pkg to Iru {base} as Custom App demo (update 42)")
    );
}

#[test]
fn a_snapshot_run_does_not_dispatch_the_publisher() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use anodizer_core::stage::Stage;
    let dir = tempfile::tempdir().unwrap();
    let (addr, log) = spawn_scripted_responder_with(create_routes);
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .snapshot(true)
        .env("IRU_API_TOKEN", "tok")
        .build();
    ctx.config.iru = base_cfg(&format!("http://{addr}"));
    ctx.artifacts.add(file_artifact(
        dir.path(),
        "demo.pkg",
        ArtifactKind::MacOsPackage,
        b"m",
    ));
    crate::PublishStage
        .run(&mut ctx)
        .expect("a snapshot skips publish");
    assert!(requests(&log).is_empty());
}

// ---------------------------------------------------------------------------
// Config modes
// ---------------------------------------------------------------------------

fn crate_cfg(name: &str, tag_template: &str) -> CrateConfig {
    CrateConfig {
        name: name.to_string(),
        path: format!("crates/{name}"),
        tag_template: Some(tag_template.to_string()),
        ..Default::default()
    }
}

fn names_of(lines: &[String]) -> Vec<String> {
    let mut names: Vec<String> = lines
        .iter()
        .filter_map(|l| l.split(" as Custom App ").nth(1))
        .map(|rest| rest.trim_end_matches(" (create)").to_string())
        .collect();
    names.sort();
    names
}

#[test]
fn a_single_crate_renders_the_name_from_the_root_scope() {
    let (lines, _, _) = dry_run(
        |c| c.name = Some("{{ ProjectName }} {{ Version }}".to_string()),
        |d| {
            vec![file_artifact(
                d,
                "demo.pkg",
                ArtifactKind::MacOsPackage,
                b"m",
            )]
        },
        |_| {},
    );
    assert_eq!(names_of(&lines), ["demo 1.2.3"]);
}

#[test]
fn a_lockstep_workspace_publishes_every_crate_at_one_version() {
    let (lines, _, _) = dry_run(
        |c| c.name = Some("{{ ArtifactName }} {{ Version }}".to_string()),
        |d| {
            let mut b = file_artifact(d, "b.pkg", ArtifactKind::MacOsPackage, b"b");
            b.crate_name = "beta".to_string();
            let mut a = file_artifact(d, "a.pkg", ArtifactKind::MacOsPackage, b"a");
            a.crate_name = "alpha".to_string();
            vec![a, b]
        },
        |ctx| {
            ctx.config.crates = vec![
                crate_cfg("alpha", "v{{ Version }}"),
                crate_cfg("beta", "v{{ Version }}"),
            ];
        },
    );
    assert_eq!(names_of(&lines), ["a.pkg 1.2.3", "b.pkg 1.2.3"]);
}

#[test]
fn a_per_crate_workspace_renders_each_name_at_its_crates_version() {
    let (lines, _, _) = dry_run(
        |c| c.name = Some("{{ ArtifactName }} {{ Version }}".to_string()),
        |d| {
            let mut a = file_artifact(d, "a.pkg", ArtifactKind::MacOsPackage, b"a");
            a.crate_name = "alpha".to_string();
            let mut b = file_artifact(d, "b.pkg", ArtifactKind::MacOsPackage, b"b");
            b.crate_name = "beta".to_string();
            vec![a, b]
        },
        |ctx| {
            ctx.config.crates = vec![
                crate_cfg("alpha", "alpha-v{{ Version }}"),
                crate_cfg("beta", "beta-v{{ Version }}"),
            ];
            ctx.planned_crate_versions
                .insert("alpha".to_string(), "0.4.0".to_string());
            ctx.planned_crate_versions
                .insert("beta".to_string(), "2.1.0".to_string());
        },
    );
    assert_eq!(names_of(&lines), ["a.pkg 0.4.0", "b.pkg 2.1.0"]);
}

// ---------------------------------------------------------------------------
// The docs page
// ---------------------------------------------------------------------------

const DOCS_URL: &str = "https://acme.api.kandji.io";

/// The ```text blocks of the Iru page, each as its lines.
fn quoted_text_blocks() -> Vec<Vec<String>> {
    let page = anodizer_core::test_helpers::docs_pages::read_docs_page("publish/iru.md");
    anodizer_core::test_helpers::docs_pages::fenced_blocks(&page)
        .into_iter()
        .filter(|b| b.language() == "text")
        .map(|b| b.body.lines().map(str::to_string).collect())
        .collect()
}

#[test]
fn the_lines_quoted_in_the_iru_docs_are_what_the_publisher_prints() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let blocks = quoted_text_blocks();
    assert_eq!(blocks.len(), 4, "{blocks:?}");

    // The update refusal.
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = base_cfg(DOCS_URL);
    cfg.library_item_id = Some("42".to_string());
    let artifacts = vec![
        file_artifact(dir.path(), "a.pkg", ArtifactKind::MacOsPackage, b"a"),
        file_artifact(dir.path(), "b.pkg", ArtifactKind::MacOsPackage, b"b"),
    ];
    let (mut ctx, _) = ctx_with(cfg, artifacts);
    assert_eq!(vec![err_text(run(&mut ctx))], blocks[0]);

    // The two selection skips.
    let linux_path = dir.path().join("demo.zip");
    std::fs::write(&linux_path, b"l").unwrap();
    let linux = artifact(
        linux_path,
        "demo.zip",
        ArtifactKind::Archive,
        Some("x86_64-unknown-linux-gnu"),
        "demo",
    );
    assert_eq!(
        vec![
            run_expecting_skip(|_| {}, Vec::new()),
            run_expecting_skip(|_| {}, vec![linux]),
        ],
        blocks[1]
    );

    // The dry run.
    let mut cfg = base_cfg(DOCS_URL);
    cfg.name = Some("MyApp {{ Version }}".to_string());
    let a = file_artifact(
        dir.path(),
        "myapp-1.4.0.pkg",
        ArtifactKind::MacOsPackage,
        b"m",
    );
    let (mut ctx, capture) = ctx_tagged("v1.4.0", cfg, vec![a], &[], true);
    run(&mut ctx).unwrap();
    let printed: Vec<String> = messages(&capture)
        .into_iter()
        .filter(|m| m.starts_with("(dry-run)"))
        .collect();
    assert_eq!(printed, blocks[2]);

    // The job summary line, from a real create; the page's URL stands for
    // the responder's.
    let (addr, _) = spawn_scripted_responder_with(|addr| {
        vec![
            route("GET", APPS, reply("200 OK", EMPTY_LIST), None),
            route("POST", UPLOAD, ticket(addr, "fk-1"), None),
            route("POST", "/s3", S3_OK, None),
            route(
                "POST",
                APPS,
                reply(
                    "201 Created",
                    r#"{"id":"0f3c9b2e-6a1d-4c8e-b7f5-2d9e1a4c6b80","name":"MyApp 1.4.0"}"#,
                ),
                None,
            ),
        ]
    });
    let base = format!("http://{addr}");
    let mut cfg = base_cfg(&base);
    cfg.name = Some("MyApp {{ Version }}".to_string());
    let a = file_artifact(
        dir.path(),
        "myapp-1.4.0.pkg",
        ArtifactKind::MacOsPackage,
        b"m",
    );
    let (mut ctx, _) = ctx_tagged("v1.4.0", cfg, vec![a], &[("IRU_API_TOKEN", "tok")], false);
    let evidence = run(&mut ctx).unwrap();
    let report = anodizer_core::publish_report::PublishReport {
        results: vec![anodizer_core::publish_report::PublisherResult {
            name: "iru".to_string(),
            group: anodizer_core::PublisherGroup::Manager,
            required: true,
            outcome: PublisherOutcome::Succeeded,
            evidence: Some(evidence),
            entry_skips: Vec::new(),
            entry_owners: Default::default(),
            crate_name: None,
        }],
        ..Default::default()
    };
    let lines: Vec<String> = anodizer_core::step_summary::summary_lines(Some(&report), &ctx)
        .into_iter()
        .map(|l| format!("- {l}").replace(&base, DOCS_URL))
        .collect();
    assert_eq!(lines, blocks[3]);
}

// ---------------------------------------------------------------------------
// Listing pages
// ---------------------------------------------------------------------------

fn next_page(next: &str) -> anyhow::Result<String> {
    let base = reqwest::Url::parse("https://acme.api.kandji.io").unwrap();
    let page =
        reqwest::Url::parse("https://acme.api.kandji.io/api/v1/library/custom-apps").unwrap();
    super::api::next_page(&base, &page, next, false).map(|u| u.to_string())
}

#[test]
fn a_next_link_to_another_host_or_with_a_user_name_is_refused() {
    for next in [
        "https://acme.api.kandji.io.attacker.example/x",
        "https://acme.api.kandji.io@evil.example/",
        "https://user:pw@acme.api.kandji.io/api/v1/library/custom-apps?page=2",
        "http://acme.api.kandji.io/api/v1/library/custom-apps?page=2",
        "https://acme.api.kandji.io:8443/api/v1/library/custom-apps?page=2",
        "//evil.example/api",
    ] {
        let err = format!("{:#}", next_page(next).expect_err(next));
        assert!(
            err.starts_with(
                "the listing page https://acme.api.kandji.io/api/v1/library/custom-apps links to "
            ) && err.contains("which is not on https://acme.api.kandji.io"),
            "{next}: {err}"
        );
    }
}

#[test]
fn a_relative_next_link_is_resolved_against_the_page_it_came_from() {
    assert_eq!(
        next_page("/api/v1/library/custom-apps?cursor=2").unwrap(),
        "https://acme.api.kandji.io/api/v1/library/custom-apps?cursor=2"
    );
    assert_eq!(
        next_page("?cursor=2").unwrap(),
        "https://acme.api.kandji.io/api/v1/library/custom-apps?cursor=2"
    );
    assert_eq!(
        next_page("custom-apps?cursor=2").unwrap(),
        "https://acme.api.kandji.io/api/v1/library/custom-apps?cursor=2"
    );
    assert_eq!(
        next_page("https://acme.api.kandji.io:443/api/v1/library/custom-apps?cursor=3").unwrap(),
        "https://acme.api.kandji.io/api/v1/library/custom-apps?cursor=3"
    );
}

/// Reconcile one `a.pkg` create against the listing `routes` serve.
fn reconcile_listing(
    routes: impl FnOnce(std::net::SocketAddr) -> Vec<ScriptedRoute>,
) -> (ReconcileState, Requests, LogCapture, String) {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let dir = tempfile::tempdir().unwrap();
    let (addr, log) = spawn_scripted_responder_with(routes);
    let a = file_artifact(dir.path(), "a.pkg", ArtifactKind::MacOsPackage, b"a");
    let mut cfg = base_cfg(&format!("http://{addr}"));
    cfg.name = Some("{{ ArtifactName }}".to_string());
    let (mut ctx, capture) = ctx_with(cfg, vec![a]);
    let state = IruPublisher::new().reconcile(&mut ctx).unwrap();
    (state, log, capture, format!("http://{addr}"))
}

fn warned(capture: &LogCapture, needle: &str) -> bool {
    capture
        .all_messages()
        .into_iter()
        .any(|(level, m)| level == LogLevel::Warn && m.contains(needle))
}

#[test]
fn a_relative_next_link_is_followed_on_the_api_host() {
    let sha = sha_of(b"a");
    let (state, log, _, _) = reconcile_listing(move |_| {
        let page1 = format!(r#"{{"results":[],"next":"{APPS}?cursor=2"}}"#);
        let page2 =
            format!(r#"{{"results":[{{"id":"1","name":"a.pkg","sha256":"{sha}"}}],"next":null}}"#);
        vec![
            route("GET", APPS, reply("200 OK", &page1), None),
            route(
                "GET",
                leak(format!("{APPS}?cursor=2")),
                reply("200 OK", &page2),
                None,
            ),
        ]
    });
    assert!(
        matches!(state, ReconcileState::Complete { ref note } if note == "Iru already holds a.pkg (1)"),
        "{state:?}"
    );
    let second = calls(&log, "GET", leak(format!("{APPS}?cursor=2")));
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].header("authorization"), Some("Bearer tok"));
}

#[test]
fn a_next_link_off_the_api_host_reconciles_unknown_with_a_warning_and_no_request() {
    let (state, log, capture, base) = reconcile_listing(|addr| {
        let page = format!(r#"{{"results":[],"next":"http://{addr}@evil.example/x"}}"#);
        vec![route("GET", APPS, reply("200 OK", &page), None)]
    });
    assert!(
        matches!(state, ReconcileState::Unknown { ref reason } if reason.contains("which is not on")),
        "{state:?}"
    );
    assert_eq!(requests(&log).len(), 1, "the token goes nowhere else");
    assert!(
        warned(
            &capture,
            &format!(
                "could not read what Iru {base} holds: the listing page {base}{APPS} links to"
            )
        ),
        "{:?}",
        messages(&capture)
    );
}

#[test]
fn a_next_link_back_to_a_page_already_read_stops_the_listing() {
    let (state, log, capture, base) = reconcile_listing(|addr| {
        let page = format!(r#"{{"results":[],"next":"http://{addr}{APPS}"}}"#);
        vec![route("GET", APPS, reply("200 OK", &page), None)]
    });
    let expected =
        format!("the listing page {base}{APPS} links back to {base}{APPS}, a page already read");
    assert!(
        matches!(state, ReconcileState::Unknown { ref reason } if *reason == expected),
        "{state:?}"
    );
    assert_eq!(requests(&log).len(), 1);
    assert!(warned(&capture, &expected));
}

#[test]
fn a_next_link_differing_only_in_its_fragment_is_a_page_already_read() {
    let (state, log, _, base) = reconcile_listing(|addr| {
        let page1 = format!(r#"{{"results":[],"next":"http://{addr}{APPS}?page=1#a"}}"#);
        let page2 = r##"{"results":[],"next":"#b"}"##;
        vec![
            route("GET", APPS, reply("200 OK", &page1), None),
            route(
                "GET",
                leak(format!("{APPS}?page=1")),
                reply("200 OK", page2),
                None,
            ),
        ]
    });
    let expected = format!(
        "the listing page {base}{APPS}?page=1 links back to {base}{APPS}?page=1, a page already read"
    );
    assert!(
        matches!(state, ReconcileState::Unknown { ref reason } if *reason == expected),
        "{state:?}"
    );
    assert_eq!(requests(&log).len(), 2, "the second GET is the last");
}

#[test]
fn an_error_body_is_cut_to_a_bounded_excerpt() {
    let body = "x".repeat(10 * 1024);
    let text = super::api::status_text(reqwest::StatusCode::BAD_GATEWAY, &body);
    assert!(text.starts_with("got status code 502: xxx"), "{text}");
    assert!(text.len() < 600, "{} bytes", text.len());
    assert!(
        text.ends_with(anodizer_core::text::TRUNCATION_ELLIPSIS),
        "{text}"
    );
}

#[test]
fn a_listing_longer_than_the_page_bound_stops() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, log) = spawn_scripted_responder_with(|addr| {
        (1..=3)
            .map(|n| {
                let path = if n == 1 {
                    APPS
                } else {
                    leak(format!("{APPS}?page={n}"))
                };
                let page = format!(
                    r#"{{"results":[],"next":"http://{addr}{APPS}?page={}"}}"#,
                    n + 1
                );
                route("GET", path, reply("200 OK", &page), None)
            })
            .collect()
    });
    let api = super::api::IruApi::new(
        &anodizer_core::http::RenderedUrl::new(format!("http://{addr}"), false),
        "tok",
        anodizer_core::retry::RetryPolicy::PREFLIGHT,
        None,
        anodizer_core::test_helpers::test_logger(),
    )
    .unwrap();
    let err = format!("{:#}", api.list_at_most(2).expect_err("the bound stops it"));
    assert_eq!(err, "the listing runs past 2 pages");
    assert_eq!(requests(&log).len(), 2);
}

// ---------------------------------------------------------------------------
// Update evidence, retry waits and the paths the runs above leave out
// ---------------------------------------------------------------------------

#[test]
fn an_update_records_the_file_and_name_the_item_held_before() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let dir = tempfile::tempdir().unwrap();
    let (addr, log) = spawn_scripted_responder_with(|addr| {
        vec![
            route(
                "GET",
                "/api/v1/library/custom-apps/42",
                reply(
                    "200 OK",
                    r#"{"id":"42","name":"Old","file_key":"fk-old","sha256":"00"}"#,
                ),
                None,
            ),
            route("POST", UPLOAD, ticket(addr, "fk-new"), None),
            route("POST", "/s3", S3_OK, None),
            route(
                "PATCH",
                "/api/v1/library/custom-apps/42",
                reply("200 OK", r#"{"id":"42","name":"New"}"#),
                None,
            ),
        ]
    });
    let a = file_artifact(dir.path(), "demo.pkg", ArtifactKind::MacOsPackage, b"m");
    let mut cfg = base_cfg(&format!("http://{addr}"));
    cfg.library_item_id = Some("42".to_string());
    cfg.name = Some("New".to_string());
    let (mut ctx, _) = ctx_with(cfg, vec![a]);
    let evidence = run(&mut ctx).expect("the update succeeds");
    assert_eq!(
        calls(&log, "PATCH", "/api/v1/library/custom-apps/42").len(),
        1
    );
    let t = targets(&evidence);
    assert_eq!(t[0].mode, IruMode::Updated);
    assert_eq!(t[0].previous_file_key.as_deref(), Some("fk-old"));
    assert_eq!(t[0].previous_name.as_deref(), Some("Old"));
}

#[test]
fn a_failed_read_of_the_item_stops_an_update_before_any_upload() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (text, log, kept) = run_failing(
        |_| {
            vec![route(
                "GET",
                "/api/v1/library/custom-apps/42",
                reply("500 Internal Server Error", "boom"),
                None,
            )]
        },
        |c| c.library_item_id = Some("42".to_string()),
    );
    assert_eq!(
        text,
        "could not read library item 42 before updating it, so a rollback could not restore its file: iru get: exhausted retry attempts: got status code 500: boom"
    );
    assert!(calls(&log, "POST", UPLOAD).is_empty());
    assert!(calls(&log, "PATCH", "/api/v1/library/custom-apps/42").is_empty());
    assert!(kept.is_none());
}

#[test]
fn a_rate_limited_update_waits_the_seconds_retry_after_asks_for() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let dir = tempfile::tempdir().unwrap();
    let (addr, log) = spawn_scripted_responder_with(|addr| {
        vec![
            route("POST", UPLOAD, ticket(addr, "fk"), None),
            route("POST", "/s3", S3_OK, None),
            route(
                "PATCH",
                "/api/v1/library/custom-apps/42",
                "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 2\r\nContent-Length: 4\r\n\r\nslow",
                Some(1),
            ),
            route(
                "PATCH",
                "/api/v1/library/custom-apps/42",
                reply("200 OK", r#"{"id":"42"}"#),
                None,
            ),
        ]
    });
    let a = file_artifact(dir.path(), "demo.pkg", ArtifactKind::MacOsPackage, b"m");
    let mut cfg = base_cfg(&format!("http://{addr}"));
    cfg.library_item_id = Some("42".to_string());
    let (mut ctx, capture) = ctx_with(cfg, vec![a]);
    let started = std::time::Instant::now();
    run(&mut ctx).expect("the retry after the wait succeeds");
    assert!(
        started.elapsed() >= std::time::Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(
        calls(&log, "PATCH", "/api/v1/library/custom-apps/42").len(),
        2
    );
    assert!(
        warned(&capture, "retrying in 2s"),
        "{:?}",
        messages(&capture)
    );
}

#[test]
fn a_create_answered_429_is_sent_again() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let dir = tempfile::tempdir().unwrap();
    let (addr, log) = spawn_scripted_responder_with(|addr| {
        vec![
            route("GET", APPS, reply("200 OK", EMPTY_LIST), None),
            route("POST", UPLOAD, ticket(addr, "fk"), None),
            route("POST", "/s3", S3_OK, None),
            route(
                "POST",
                APPS,
                reply("429 Too Many Requests", "slow"),
                Some(1),
            ),
            route("POST", APPS, reply("201 Created", r#"{"id":"i1"}"#), None),
        ]
    });
    let a = file_artifact(dir.path(), "demo.pkg", ArtifactKind::MacOsPackage, b"m");
    let (mut ctx, _) = ctx_with(base_cfg(&format!("http://{addr}")), vec![a]);
    run(&mut ctx).expect("the second create succeeds");
    assert_eq!(calls(&log, "POST", APPS).len(), 2);
}

#[test]
fn an_s3_upload_retries_a_5xx_and_sends_a_4xx_once() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let dir = tempfile::tempdir().unwrap();
    let (addr, log) = spawn_scripted_responder_with(|addr| {
        let mut routes = create_routes(addr);
        routes.insert(
            2,
            route(
                "POST",
                "/s3",
                reply("500 Internal Server Error", "busy"),
                Some(1),
            ),
        );
        routes
    });
    let a = file_artifact(dir.path(), "demo.pkg", ArtifactKind::MacOsPackage, b"m");
    let (mut ctx, _) = ctx_with(base_cfg(&format!("http://{addr}")), vec![a]);
    run(&mut ctx).expect("the second upload succeeds");
    assert_eq!(calls(&log, "POST", "/s3").len(), 2);

    let (_, log, _) = run_failing(
        |addr| {
            vec![
                route("POST", UPLOAD, ticket(addr, "fk"), None),
                route("POST", "/s3", reply("403 Forbidden", "AccessDenied"), None),
            ]
        },
        |_| {},
    );
    assert_eq!(calls(&log, "POST", "/s3").len(), 1, "a 4xx is not repeated");
}

#[test]
fn a_listed_item_without_a_sha256_is_read_again_on_its_own() {
    let sha = sha_of(b"a");
    let (state, log, _, _) = reconcile_listing(move |_| {
        let item = format!(r#"{{"id":"1","name":"a.pkg","sha256":"{sha}"}}"#);
        vec![
            route(
                "GET",
                APPS,
                reply(
                    "200 OK",
                    r#"{"results":[{"id":"1","name":"a.pkg"},{"id":"2","name":"other"}],"next":null}"#,
                ),
                None,
            ),
            route(
                "GET",
                "/api/v1/library/custom-apps/1",
                reply("200 OK", &item),
                None,
            ),
        ]
    });
    assert!(
        matches!(state, ReconcileState::Complete { ref note } if note == "Iru already holds a.pkg (1)"),
        "{state:?}"
    );
    assert_eq!(calls(&log, "GET", "/api/v1/library/custom-apps/1").len(), 1);
    assert!(
        calls(&log, "GET", "/api/v1/library/custom-apps/2").is_empty(),
        "an item of another name is not read"
    );
}

#[test]
fn create_mode_reconciles_unknown_when_no_item_of_the_name_reports_a_sha256() {
    let (state, _, _, _) = reconcile_listing(|_| {
        vec![
            route(
                "GET",
                APPS,
                reply(
                    "200 OK",
                    r#"{"results":[{"id":"1","name":"a.pkg"}],"next":null}"#,
                ),
                None,
            ),
            route(
                "GET",
                "/api/v1/library/custom-apps/1",
                reply("200 OK", r#"{"id":"1","name":"a.pkg"}"#),
                None,
            ),
        ]
    });
    assert!(
        matches!(state, ReconcileState::Unknown { ref reason } if reason.contains("no sha256")),
        "{state:?}"
    );
}

/// An update whose record names no earlier file cannot be restored by any
/// run: the item is left in place by design, so the row neither fails nor
/// keeps the tags.
#[test]
fn rollback_of_an_update_with_no_recorded_file_leaves_it_by_design() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, log) = spawn_scripted_responder_with(|_| Vec::new());
    let evidence = evidence_of(vec![snapshot(
        &format!("http://{addr}"),
        "42",
        IruMode::Updated,
    )]);
    let (mut ctx, capture) = ctx_with(base_cfg("http://iru.invalid"), Vec::new());
    let err = IruPublisher::new()
        .rollback(&mut ctx, &evidence)
        .expect_err("the item stays as the release left it");
    let by_design = err
        .downcast_ref::<anodizer_core::LeftInPlaceByDesign>()
        .unwrap_or_else(|| panic!("left by design, not failed: {err:#}"));
    assert_eq!(by_design.targets, ["Custom App demo (42)"]);
    assert!(requests(&log).is_empty());
    assert!(warned(
        &capture,
        "could not restore Custom App demo (42): the file it held before was not recorded; point it back by hand in Iru"
    ));
    assert!(has_message(
        &capture,
        "iru rollback complete: 0 Custom Apps undone, 1 Custom App left in place by design, 0 failures"
    ));
}

#[test]
fn rollback_without_a_token_warns_and_sends_nothing() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, log) = spawn_scripted_responder_with(|_| Vec::new());
    let t = snapshot(&format!("http://{addr}"), "i1", IruMode::Created);
    let (mut ctx, capture) = ctx_with_env(base_cfg("http://iru.invalid"), Vec::new(), &[], false);
    let err = IruPublisher::new()
        .rollback(&mut ctx, &evidence_of(vec![t]))
        .expect_err("a rollback with no token leaves the Custom App in place");
    assert!(requests(&log).is_empty());
    assert_eq!(
        format!("{err:#}"),
        "iru rollback left 1 Custom App in place: set iru.api_token or $IRU_API_TOKEN and run `anodizer tag rollback` again"
    );
    assert!(capture.warn_messages().is_empty());
}

#[test]
fn a_defaulted_snapshot_is_left_alone_by_rollback() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    assert_eq!(IruTargetSnapshot::default().mode, IruMode::Existing);
    let t = IruTargetSnapshot {
        library_item_id: "1".to_string(),
        ..Default::default()
    };
    let (log, _, _) = rollback(
        base_cfg("http://iru.invalid"),
        &evidence_of(vec![t]),
        |_| Vec::new(),
        None,
    );
    assert!(requests(&log).is_empty());
}

#[test]
fn a_missing_library_item_warns_when_not_required() {
    let (check, _) = preflight(Some(false), Some("42"), |_| Vec::new());
    assert!(
        matches!(check, PreflightCheck::Warning(ref w) if w.contains("library item 42 not found")),
        "{check:?}"
    );
}

#[test]
fn preflight_refuses_a_library_item_id_that_renders_empty() {
    let (check, log) = preflight(None, Some("{{ \"\" }}"), |_| {
        vec![route(
            "GET",
            leak(format!("{APPS}?limit=1")),
            reply("200 OK", EMPTY_LIST),
            None,
        )]
    });
    assert!(
        matches!(check, PreflightCheck::Blocker(ref b) if b == "preflight: iru: library_item_id templated to an empty string"),
        "{check:?}"
    );
    assert!(requests(&log).is_empty());
}

#[test]
fn the_closing_line_counts_created_updated_and_existing_apart() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let dir = tempfile::tempdir().unwrap();
    let sha = sha_of(b"a");
    let (addr, _) = spawn_scripted_responder_with(move |addr| {
        let listing =
            format!(r#"{{"results":[{{"id":"1","name":"a.pkg","sha256":"{sha}"}}],"next":null}}"#);
        vec![
            route("GET", APPS, reply("200 OK", &listing), None),
            route("POST", UPLOAD, ticket(addr, "fk"), None),
            route("POST", "/s3", S3_OK, None),
            route("POST", APPS, reply("201 Created", r#"{"id":"2"}"#), None),
        ]
    });
    let a = file_artifact(dir.path(), "a.pkg", ArtifactKind::MacOsPackage, b"a");
    let b = file_artifact(dir.path(), "b.pkg", ArtifactKind::MacOsPackage, b"b");
    let mut cfg = base_cfg(&format!("http://{addr}"));
    cfg.name = Some("{{ ArtifactName }}".to_string());
    let (mut ctx, capture) = ctx_with(cfg, vec![a, b]);
    run(&mut ctx).unwrap();
    assert!(
        has_message(
            &capture,
            &format!("created 1 Custom App, 1 already present on Iru http://{addr}")
        ),
        "{:?}",
        messages(&capture)
    );
}

#[test]
fn a_file_upload_outlasts_the_api_request_limit() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.pkg");
    std::fs::write(&path, vec![7u8; 64 * 1024]).unwrap();
    let (addr, log) =
        anodizer_core::test_helpers::scripted_responder::spawn_scripted_responder_with_delays(
            vec![(
                route("POST", "/s3", S3_OK, None),
                std::time::Duration::from_millis(450),
            )],
        );
    let api = super::api::IruApi {
        client: anodizer_core::http::UPLOAD_POLICY
            .blocking_builder(std::time::Duration::from_millis(200))
            .build()
            .unwrap(),
        base: format!("http://{addr}"),
        base_carries_secret: false,
        token: "tok".to_string(),
        policy: anodizer_core::retry::RetryPolicy::PREFLIGHT,
        deadline: None,
        log: anodizer_core::test_helpers::test_logger(),
    };
    let ticket = super::api::UploadTicket {
        post_url: format!("http://{addr}/s3"),
        post_data: serde_json::Map::new(),
        file_key: "fk".to_string(),
    };
    api.upload_file(&ticket, &path, "a.pkg")
        .expect("the upload keeps its own deadline, longer than the request limit");
    assert_eq!(calls(&log, "POST", "/s3").len(), 1);
}

/// An API base rendered from a secret variable prints its origin alone in
/// the API's errors.
#[test]
fn an_api_base_carrying_a_secret_prints_its_origin_only() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, _calls) =
        anodizer_core::test_helpers::responder::spawn_oneshot_http_responder(vec![
            "HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\nnot json",
        ]);
    let api = super::api::IruApi::new(
        &anodizer_core::http::RenderedUrl::new(format!("http://{addr}/SECRETPATH"), true),
        "tok",
        anodizer_core::retry::RetryPolicy::PREFLIGHT,
        None,
        anodizer_core::test_helpers::test_logger(),
    )
    .unwrap();
    let err = format!("{:#}", api.get("0f3c").expect_err("not JSON"));
    assert!(!err.contains("SECRETPATH"), "{err}");
    assert!(
        err.contains(&format!("invalid response from http://{addr}")),
        "{err}"
    );
}
