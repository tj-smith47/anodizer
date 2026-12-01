use super::*;
use anodizer_core::config::{CloudSmithConfig, Config, StringOrBool};
use anodizer_core::context::{Context, ContextOptions};
use anodizer_core::test_helpers::TestContextBuilder;
use anodizer_core::{EnvRequirement, PreflightCheck, PublishEvidence, Publisher, PublisherGroup};

/// Build a plain (non-dry-run) Context carrying `cloudsmiths` config so the
/// filter/requirements helpers see live entries.
fn ctx_with_cloudsmiths(entries: Vec<CloudSmithConfig>) -> Context {
    let config = Config {
        cloudsmiths: Some(entries),
        ..Default::default()
    };
    Context::new(config, ContextOptions::default())
}

/// The API base every test hands the publisher, so a test that expects no
/// request still cannot reach api.cloudsmith.io.
fn refused_api_base() -> String {
    format!(
        "http://{}",
        anodizer_core::test_helpers::refusing_addr::refusing_addr()
    )
}

fn active_entry(org: &str) -> CloudSmithConfig {
    CloudSmithConfig {
        organization: Some(org.to_string()),
        repository: Some("tools".to_string()),
        ..Default::default()
    }
}

#[test]
fn cloudsmith_publisher_classification() {
    let p = CloudsmithPublisher::new();
    assert_eq!(p.name(), "cloudsmith");
    assert_eq!(p.group(), PublisherGroup::Assets);
    assert!(!p.required());
    assert_eq!(
        p.rollback_scope_needed(),
        Some("CLOUDSMITH_TOKEN package_delete")
    );
}

#[test]
fn cloudsmith_preflight_defaults_to_pass() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let ctx = TestContextBuilder::new()
        .env("ANODIZE_CLOUDSMITH_API_BASE", refused_api_base())
        .build();
    let p = CloudsmithPublisher::new();
    assert!(matches!(
        p.preflight(&ctx).expect("preflight ok"),
        PreflightCheck::Pass
    ));
}

#[test]
fn cloudsmith_rollback_warns_when_no_targets_recorded() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // Empty evidence drives rollback into the no-targets branch.
    // The capture checks that production actually invoked `log.warn`
    // with the helper-formatted message — a hand-constructed expected
    // string compared against the helper output would pass even if
    // the rollback body forgot the warn entirely.
    let capture = anodizer_core::log::LogCapture::new();
    let mut ctx = TestContextBuilder::new()
        .env("ANODIZE_CLOUDSMITH_API_BASE", refused_api_base())
        .build();
    ctx.with_log_capture(capture.clone());
    let evidence = PublishEvidence::new("cloudsmith");
    let p = CloudsmithPublisher::new();
    assert!(p.rollback(&mut ctx, &evidence).is_ok());

    let warns = capture.warn_messages();
    assert!(
        warns.iter().any(|m| m.contains("cloudsmith")
            && m.contains("upload targets")
            && m.contains("verify")),
        "expected captured warn naming publisher + target-noun + 'verify'; got: {warns:?}"
    );
}

/// Important #4 — per-target warn message renders a real cleanup
/// instruction (org/repo/filename), not a fake URL.
#[test]
fn cloudsmith_manual_cleanup_msg_is_actionable() {
    let target = CloudsmithTarget {
        org: "acme".to_string(),
        repo: "widget".to_string(),
        filename: "widget_1.0.0_amd64.deb".to_string(),
        slug: None,
        uploader: None,
    };
    let msg = cloudsmith_manual_cleanup_msg(&target);
    assert!(msg.contains("widget_1.0.0_amd64.deb"), "{msg}");
    assert!(msg.contains("acme/widget"), "{msg}");
    // The prior implementation rendered a `?filename=` URL — make
    // sure that shape can't sneak back in.
    assert!(!msg.contains("?filename="), "{msg}");
    assert!(!msg.contains("api.cloudsmith.io"), "{msg}");
}

/// Structured (org, repo, filename) tuples round-trip through
/// PublishEvidence.extra so a future schema change cannot silently
/// regress the rollback warn shape.
#[test]
fn cloudsmith_target_extra_roundtrips() {
    let targets = vec![
        CloudsmithTarget {
            org: "acme".to_string(),
            repo: "widget".to_string(),
            filename: "widget_1.0.0_amd64.deb".to_string(),
            slug: None,
            uploader: None,
        },
        CloudsmithTarget {
            org: "acme".to_string(),
            repo: "widget".to_string(),
            filename: "widget-1.0.0-1.x86_64.rpm".to_string(),
            slug: None,
            uploader: None,
        },
    ];
    let encoded = encode_cloudsmith_targets(&targets);
    let decoded = decode_cloudsmith_targets(&encoded);
    assert_eq!(decoded, targets);
}

// Slug captured at upload time round-trips through evidence so
// rollback can issue real DELETEs. Also checks the wire-format key
// for older anodizer binaries decoding this evidence.
#[test]
fn cloudsmith_target_serde_roundtrip_with_slug() {
    let targets = vec![
        CloudsmithTarget {
            org: "acme".to_string(),
            repo: "widget".to_string(),
            filename: "widget_1.0.0_amd64.deb".to_string(),
            slug: Some("aBcD1234".to_string()),
            uploader: None,
        },
        CloudsmithTarget {
            org: "acme".to_string(),
            repo: "widget".to_string(),
            filename: "widget-1.0.0-1.x86_64.rpm".to_string(),
            slug: Some("xY9Z".to_string()),
            uploader: None,
        },
    ];
    let encoded = encode_cloudsmith_targets(&targets);
    let decoded = decode_cloudsmith_targets(&encoded);
    assert_eq!(decoded, targets);
    // Wire-format check: serialize through evidence and inspect the
    // JSON to confirm the slug rides under the `cloudsmith_targets`
    // key (matches the pre-typed shape).
    let mut e = PublishEvidence::new("cloudsmith");
    e.extra = encoded;
    let s = serde_json::to_string(&e).expect("serialize");
    let v: serde_json::Value = serde_json::from_str(&s).expect("parse");
    let arr = v["extra"]["cloudsmith_targets"]
        .as_array()
        .expect("cloudsmith_targets array");
    let first = arr.first().expect("at least one entry");
    assert_eq!(first.get("slug").and_then(|s| s.as_str()), Some("aBcD1234"));
}

// Evidence written by versions before slug capture decodes with
// `slug = None`, so rollback degrades cleanly to the warn-only
// path. The snapshot's `#[serde(default)]` on `slug` powers this
// wire-compat path.
#[test]
fn cloudsmith_target_decode_tolerates_missing_slug_field() {
    // Hand-rolled JSON matching the pre-slug-capture evidence shape
    // — wrapped in the `PublishEvidence` envelope so deserialization
    // exercises the same path live evidence files take.
    let raw = r#"{
            "schema_version": 1,
            "publisher": "cloudsmith",
            "artifact_paths": [],
            "extra": {
                "cloudsmith_targets": [
                    {
                        "org": "acme",
                        "repo": "widget",
                        "filename": "widget_1.0.0_amd64.deb"
                    },
                    {
                        "org": "acme",
                        "repo": "widget",
                        "filename": "widget-1.0.0-1.x86_64.rpm"
                    }
                ]
            }
        }"#;
    let e: PublishEvidence = serde_json::from_str(raw).expect("deserialize");
    let decoded = decode_cloudsmith_targets(&e.extra);
    assert_eq!(decoded.len(), 2);
    assert!(
        decoded.iter().all(|t| t.slug.is_none()),
        "expected all slugs to decode as None for older evidence"
    );
    assert_eq!(decoded[0].filename, "widget_1.0.0_amd64.deb");
    assert_eq!(decoded[1].filename, "widget-1.0.0-1.x86_64.rpm");
}

// `null` slug values (the explicit serde shape when
// `Option<String>` is None) also decode to `slug = None`.
#[test]
fn cloudsmith_target_decode_tolerates_null_slug() {
    let raw = r#"{
            "schema_version": 1,
            "publisher": "cloudsmith",
            "artifact_paths": [],
            "extra": {
                "cloudsmith_targets": [
                    {
                        "org": "acme",
                        "repo": "widget",
                        "filename": "widget_1.0.0_amd64.deb",
                        "slug": null
                    }
                ]
            }
        }"#;
    let e: PublishEvidence = serde_json::from_str(raw).expect("deserialize");
    let decoded = decode_cloudsmith_targets(&e.extra);
    assert_eq!(decoded.len(), 1);
    assert!(decoded[0].slug.is_none());
}

#[test]
fn cloudsmith_target_extra_carries_no_secret_material() {
    // Structural check: build typed evidence and assert (a) no
    // credential-shaped keys appear AND (b) the operator-public
    // upload coordinates serialize.
    let mut e = PublishEvidence::new("cloudsmith");
    e.extra = encode_cloudsmith_targets(&[CloudsmithTarget {
        org: "acme".into(),
        repo: "widget".into(),
        filename: "widget_1.0.0_amd64.deb".into(),
        slug: Some("aBcD1234".into()),
        uploader: None,
    }]);
    let s = serde_json::to_string(&e).expect("serialize");
    assert!(!s.contains("\"token\":"), "{s}");
    assert!(!s.contains("\"password\":"), "{s}");
    assert!(!s.contains("\"pat\":"), "{s}");
    assert!(!s.contains("\"auth\":"), "{s}");
    assert!(!s.contains("\"private_key\":"), "{s}");
    assert!(!s.contains("\"secret\":"), "{s}");
    assert!(!s.contains("\"api_key\":"), "{s}");
    // Positive shape: org/repo/filename + slug present.
    assert!(s.contains("\"org\":\"acme\""), "{s}");
    assert!(s.contains("\"repo\":\"widget\""), "{s}");
    assert!(s.contains("\"filename\":\"widget_1.0.0_amd64.deb\""), "{s}");
    assert!(s.contains("\"slug\":\"aBcD1234\""), "{s}");
}

// Rollback against evidence whose targets all lack a slug
// (older `anodizer tag rollback` replays, or step-3 responses
// that omitted the slug field) leaves each package in place by design and
// never tries to issue a DELETE against the Cloudsmith API. The `CLOUDSMITH_API_KEY` is
// also absent here to make doubly sure no network call fires.
#[test]
fn cloudsmith_rollback_leaves_a_slugless_package_in_place_by_design() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // Inject an empty env source so `CLOUDSMITH_API_KEY` resolves
    // unset regardless of the ambient process env; the warn-only
    // path is forced for both the no-slug AND no-token reasons.
    let mut ctx = TestContextBuilder::new().build();
    ctx.set_env_source(
        anodizer_core::MapEnvSource::new().with("ANODIZE_CLOUDSMITH_API_BASE", refused_api_base()),
    );
    let targets = vec![
        CloudsmithTarget {
            org: "acme".to_string(),
            repo: "widget".to_string(),
            filename: "widget_1.0.0_amd64.deb".to_string(),
            slug: None,
            uploader: None,
        },
        CloudsmithTarget {
            org: "acme".to_string(),
            repo: "widget".to_string(),
            filename: "widget-1.0.0-1.x86_64.rpm".to_string(),
            slug: None,
            uploader: None,
        },
    ];
    let mut evidence = PublishEvidence::new("cloudsmith");
    evidence.extra = encode_cloudsmith_targets(&targets);
    evidence.artifact_paths = targets
        .iter()
        .map(|t| std::path::PathBuf::from(format!("{}/{}/{}", t.org, t.repo, t.filename)))
        .collect();

    let capture = anodizer_core::log::LogCapture::new();
    ctx.with_log_capture(capture.clone());
    let p = CloudsmithPublisher::new();
    let err = p
        .rollback(&mut ctx, &evidence)
        .expect_err("a slugless package is left in place by design");
    let by_design = err
        .downcast_ref::<anodizer_core::LeftInPlaceByDesign>()
        .unwrap_or_else(|| panic!("left by design, not failed: {err:#}"));
    assert_eq!(
        by_design.targets,
        ["widget_1.0.0_amd64.deb", "widget-1.0.0-1.x86_64.rpm"]
    );
    assert!(
        capture.all_messages().iter().any(|(_, m)| m
            == "cloudsmith rollback complete — 0 packages deleted, 0 packages already absent, \
                2 packages left in place by design (slug unavailable), 0 failures"),
        "{:?}",
        capture.all_messages()
    );

    // Check the exact warn-line shape so a refactor of
    // `cloudsmith_manual_cleanup_msg` can't silently regress the
    // operator instructions.
    let msg = cloudsmith_manual_cleanup_msg(&targets[0]);
    assert!(msg.contains("widget_1.0.0_amd64.deb"), "{msg}");
    assert!(msg.contains("acme/widget"), "{msg}");
    assert!(
        msg.contains("per-package slug missing from evidence"),
        "{msg}"
    );
    assert!(msg.contains("Cloudsmith dashboard"), "{msg}");
}

// `active_cloudsmith_configs` keeps only the entries whose `skip:` is inactive
// — the shared filter behind `requirements` and `config_fully_inactive`.
#[test]
fn active_cloudsmith_configs_drops_skipped_entries() {
    let ctx = ctx_with_cloudsmiths(vec![
        active_entry("keep-me"),
        CloudSmithConfig {
            organization: Some("skip-me".to_string()),
            repository: Some("tools".to_string()),
            skip: Some(StringOrBool::Bool(true)),
            ..Default::default()
        },
    ]);
    let active = active_cloudsmith_configs(&ctx);
    assert_eq!(active.len(), 1, "the skipped entry must be filtered out");
    assert_eq!(active[0].organization.as_deref(), Some("keep-me"));
}

#[test]
fn active_cloudsmith_configs_empty_without_config() {
    let ctx = TestContextBuilder::new().build();
    assert!(active_cloudsmith_configs(&ctx).is_empty());
}

// `config_fully_inactive` is `true` exactly when no active entry remains,
// so the publisher self-deactivates when every entry is skipped.
#[test]
fn config_fully_inactive_tracks_active_entries() {
    let p = CloudsmithPublisher::new();

    let all_skipped = ctx_with_cloudsmiths(vec![CloudSmithConfig {
        organization: Some("skip-me".to_string()),
        repository: Some("tools".to_string()),
        skip: Some(StringOrBool::Bool(true)),
        ..Default::default()
    }]);
    assert!(p.config_fully_inactive(&all_skipped));

    let has_active = ctx_with_cloudsmiths(vec![active_entry("keep-me")]);
    assert!(!p.config_fully_inactive(&has_active));

    let no_config = TestContextBuilder::new().build();
    assert!(p.config_fully_inactive(&no_config));
}

// `requirements` yields one `EnvAllOf` per active entry, naming that entry's
// resolved secret env var (explicit `secret_name`, else `CLOUDSMITH_TOKEN`).
#[test]
fn requirements_names_resolved_secret_env_per_active_entry() {
    let ctx = ctx_with_cloudsmiths(vec![
        active_entry("acme"),
        CloudSmithConfig {
            organization: Some("beta".to_string()),
            repository: Some("tools".to_string()),
            secret_name: Some("BETA_CLOUDSMITH_KEY".to_string()),
            ..Default::default()
        },
        // Skipped entries contribute no requirement.
        CloudSmithConfig {
            organization: Some("gamma".to_string()),
            repository: Some("tools".to_string()),
            skip: Some(StringOrBool::Bool(true)),
            ..Default::default()
        },
    ]);
    let p = CloudsmithPublisher::new();
    let reqs = p.requirements(&ctx);
    assert_eq!(
        reqs,
        vec![
            EnvRequirement::EnvAllOf {
                vars: vec!["CLOUDSMITH_TOKEN".to_string()],
            },
            EnvRequirement::EnvAllOf {
                vars: vec!["BETA_CLOUDSMITH_KEY".to_string()],
            },
        ]
    );
}

#[test]
fn requirements_empty_without_config() {
    let ctx = TestContextBuilder::new().build();
    assert!(CloudsmithPublisher::new().requirements(&ctx).is_empty());
}

// Cloudsmith supports versioned packages, so nightly uploads are allowed
// (they don't clobber stable content).
#[test]
fn skips_on_nightly_is_false() {
    assert!(!CloudsmithPublisher::new().skips_on_nightly());
}

// `retain_on_rollback` defaults to `false` (participate in rollback) and
// honours the config-supplied override.
#[test]
fn retain_on_rollback_defaults_false_and_honours_override() {
    assert!(!CloudsmithPublisher::new().retain_on_rollback());
    let opted_out = CloudsmithPublisher::with_overrides(None, Some(true));
    assert!(opted_out.retain_on_rollback());
}

/// One Cloudsmith API key authenticates the upload and the delete, so the
/// publish token satisfies the rollback scope; with no package named,
/// `CLOUDSMITH_API_KEY` is read first, and a differently named `secret_name`
/// is honored.
#[test]
fn the_publish_token_satisfies_the_rollback_scope() {
    let p = CloudsmithPublisher::new();
    let entry = |secret_name: Option<&str>| CloudSmithConfig {
        organization: Some("acme".to_string()),
        repository: Some("widget".to_string()),
        secret_name: secret_name.map(str::to_string),
        ..Default::default()
    };
    let key = |ctx: &Context| resolve_rollback_token(ctx, None).unwrap();
    let mut ctx = TestContextBuilder::new().build();
    ctx.config.cloudsmiths = Some(vec![entry(None)]);

    ctx.set_env_source(anodizer_core::MapEnvSource::new());
    assert_eq!(
        p.missing_rollback_scope(&ctx),
        Some("CLOUDSMITH_TOKEN package_delete")
    );
    assert_eq!(key(&ctx), None);

    ctx.set_env_source(anodizer_core::MapEnvSource::new().with("CLOUDSMITH_TOKEN", "pub"));
    assert_eq!(p.missing_rollback_scope(&ctx), None);
    assert_eq!(key(&ctx).as_deref(), Some("pub"));

    ctx.set_env_source(
        anodizer_core::MapEnvSource::new()
            .with("CLOUDSMITH_TOKEN", "pub")
            .with("CLOUDSMITH_API_KEY", "explicit"),
    );
    assert_eq!(key(&ctx).as_deref(), Some("explicit"));

    ctx.config.cloudsmiths = Some(vec![entry(Some("CS_PUSH"))]);
    ctx.set_env_source(anodizer_core::MapEnvSource::new().with("CS_PUSH", "named"));
    assert_eq!(key(&ctx).as_deref(), Some("named"));
    assert_eq!(p.missing_rollback_scope(&ctx), None);
}

/// The key for a package is read in the publish order: the uploading
/// entry's own token, then `CLOUDSMITH_API_KEY`, then another entry's token,
/// whichever user each authenticates as.
#[test]
fn the_rollback_key_for_a_package_is_read_in_the_publish_order() {
    let entry = |org: &str, secret_name: &str| CloudSmithConfig {
        organization: Some(org.to_string()),
        repository: Some("widget".to_string()),
        secret_name: Some(secret_name.to_string()),
        ..Default::default()
    };
    let mut ctx = TestContextBuilder::new().build();
    ctx.config.cloudsmiths = Some(vec![entry("org-b", "B_TOKEN"), entry("org-a", "A_TOKEN")]);
    let resolve = |ctx: &Context| resolve_rollback_token(ctx, Some(("org-a", "widget"))).unwrap();
    let env = |pairs: &[(&str, &str)]| {
        pairs
            .iter()
            .fold(anodizer_core::MapEnvSource::new(), |e, (k, v)| {
                e.with(*k, *v)
            })
    };

    ctx.set_env_source(env(&[
        ("A_TOKEN", "own"),
        ("CLOUDSMITH_API_KEY", "api"),
        ("B_TOKEN", "other"),
    ]));
    assert_eq!(resolve(&ctx).as_deref(), Some("own"));
    ctx.set_env_source(env(&[("CLOUDSMITH_API_KEY", "api"), ("B_TOKEN", "other")]));
    assert_eq!(resolve(&ctx).as_deref(), Some("api"));
    ctx.set_env_source(env(&[("B_TOKEN", "other")]));
    assert_eq!(resolve(&ctx).as_deref(), Some("other"));
    ctx.set_env_source(env(&[]));
    assert_eq!(resolve(&ctx), None);
}

/// The Cloudsmith page lists the rollback key order the resolver reads.
#[test]
fn the_cloudsmith_page_states_the_rollback_key_order() {
    let text = anodizer_core::test_helpers::docs_pages::read_docs_page("publish/cloudsmith.md");
    let listed: Vec<String> = text
        .lines()
        .skip_while(|l| !l.contains("The rollback reads the API key for a package in this order"))
        .skip(1)
        .skip_while(|l| l.trim().is_empty())
        .take_while(|l| !l.trim().is_empty())
        .map(|l| {
            l.split_once(". ")
                .map(|(_, item)| item.to_string())
                .unwrap_or_else(|| panic!("a numbered item: {l}"))
        })
        .collect();
    let expected: Vec<String> = ROLLBACK_TOKEN_ORDER
        .iter()
        .map(|item| format!("{item}."))
        .collect();
    assert_eq!(listed, expected);
}

/// The rollback DELETE sends a key without the whitespace around it, and a
/// key that is only whitespace falls through to the next key in the order.
#[test]
fn rollback_sends_the_env_key_trimmed() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use anodizer_core::test_helpers::scripted_responder::{
        ScriptedRoute, spawn_scripted_responder,
    };
    let authorization_for = |own: &str, api_key: &str| -> Option<String> {
        let (addr, log_recorder) = spawn_scripted_responder(vec![ScriptedRoute {
            method: "DELETE",
            path_pattern: "/packages/acme/widget/slug-1/",
            response: "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n",
            times: None,
        }]);
        let mut ctx = TestContextBuilder::new().build();
        ctx.config.cloudsmiths = Some(vec![CloudSmithConfig {
            organization: Some("acme".to_string()),
            repository: Some("widget".to_string()),
            ..Default::default()
        }]);
        ctx.set_env_source(
            anodizer_core::MapEnvSource::new()
                .with("ANODIZE_CLOUDSMITH_API_BASE", format!("http://{addr}"))
                .with("CLOUDSMITH_API_KEY", api_key)
                .with("CLOUDSMITH_TOKEN", own),
        );
        let target = CloudsmithTarget {
            org: "acme".to_string(),
            repo: "widget".to_string(),
            filename: "widget_1.0.0_amd64.deb".to_string(),
            slug: Some("slug-1".to_string()),
            uploader: None,
        };
        let mut evidence = PublishEvidence::new("cloudsmith");
        evidence.extra = encode_cloudsmith_targets(std::slice::from_ref(&target));
        CloudsmithPublisher::new()
            .rollback(&mut ctx, &evidence)
            .expect("rollback ok");
        let entries = log_recorder.lock().unwrap();
        entries
            .first()
            .and_then(|e| e.header("Authorization"))
            .map(str::to_string)
    };

    assert_eq!(
        authorization_for(" pub\n", "key").as_deref(),
        Some("token pub")
    );
    assert_eq!(
        authorization_for(" \t\n", "  key \n").as_deref(),
        Some("token key")
    );
}

/// A rollback run again after an earlier pass deleted the package gets 404
/// or 410. The package is absent only when the repository does not list it
/// and the key authenticates as the user the upload recorded; a package
/// still listed, or a list that cannot be read, keeps the row failed; a key
/// of another user, a record with no uploader, or a user that cannot be read
/// is "cannot tell" (an `AbsenceUnproven`); a 401 or 403 on the DELETE fails
/// with no further request.
#[test]
fn a_cloudsmith_delete_reads_absent_only_when_the_uploaders_key_no_longer_lists_the_package() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use anodizer_core::test_helpers::scripted_responder::{
        ScriptedRoute, spawn_scripted_responder,
    };
    let response = |status: &str, body: &str| -> &'static str {
        Box::leak(
            format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_boxed_str(),
        )
    };
    const LIST: &str =
        "/packages/acme/widget/?query=filename%3Awidget_1.0.0_amd64.deb&page=1&page_size=100";
    const LISTED: &str = r#"[{"filename":"widget_1.0.0_amd64.deb","checksum_md5":"ab"}]"#;
    const ALICE: &str = r#"{"authenticated":true,"slug":"alice"}"#;
    const BOB: &str = r#"{"authenticated":true,"slug":"bob"}"#;
    #[derive(Debug, PartialEq)]
    enum Want {
        Absent,
        Failed(&'static str),
        Unproven(&'static str),
    }
    // (status, body) of a mocked GET, or None when the request is never made
    type Answer = Option<(&'static str, &'static str)>;
    // (case, recorded uploader, DELETE, package list, /user/self/, outcome)
    type Case = (
        &'static str,
        Option<&'static str>,
        &'static str,
        Answer,
        Answer,
        Want,
    );
    let cases: [Case; 9] = [
        (
            "404, unlisted, same user",
            Some("alice"),
            "404 Not Found",
            Some(("200 OK", "[]")),
            Some(("200 OK", ALICE)),
            Want::Absent,
        ),
        (
            "410, unlisted, same user",
            Some("alice"),
            "410 Gone",
            Some(("200 OK", "[]")),
            Some(("200 OK", ALICE)),
            Want::Absent,
        ),
        (
            "404, still listed",
            Some("alice"),
            "404 Not Found",
            Some(("200 OK", LISTED)),
            Some(("200 OK", ALICE)),
            Want::Failed("still lists widget_1.0.0_amd64.deb"),
        ),
        (
            "404, list refused",
            Some("alice"),
            "404 Not Found",
            Some(("403 Forbidden", "{}")),
            Some(("200 OK", ALICE)),
            Want::Unproven("cannot tell an absent target from one this credential cannot see"),
        ),
        (
            "404, unlisted, another user",
            Some("alice"),
            "404 Not Found",
            Some(("200 OK", "[]")),
            Some(("200 OK", BOB)),
            Want::Unproven("the key authenticates as 'bob', and the upload was made as 'alice'"),
        ),
        (
            "404, unlisted, old record",
            None,
            "404 Not Found",
            Some(("200 OK", "[]")),
            Some(("200 OK", ALICE)),
            Want::Unproven("the record names no uploading user"),
        ),
        (
            "404, unlisted, user unreadable",
            Some("alice"),
            "404 Not Found",
            Some(("200 OK", "[]")),
            Some(("401 Unauthorized", "{}")),
            Want::Unproven("reading the key's user failed"),
        ),
        (
            "401 on the DELETE",
            Some("alice"),
            "401 Unauthorized",
            None,
            None,
            Want::Failed("401"),
        ),
        (
            "403 on the DELETE",
            Some("alice"),
            "403 Forbidden",
            None,
            None,
            Want::Failed("403"),
        ),
    ];
    for (case, uploader, delete, list, user, want) in cases {
        let mut routes = vec![ScriptedRoute {
            method: "DELETE",
            path_pattern: "/packages/acme/widget/slug-1/",
            response: response(delete, ""),
            times: None,
        }];
        if let Some((status, body)) = list {
            routes.push(ScriptedRoute {
                method: "GET",
                path_pattern: LIST,
                response: response(status, body),
                times: None,
            });
        }
        if let Some((status, body)) = user {
            routes.push(ScriptedRoute {
                method: "GET",
                path_pattern: "/user/self/",
                response: response(status, body),
                times: None,
            });
        }
        let (addr, requests) = spawn_scripted_responder(routes);
        let mut ctx = TestContextBuilder::new().build();
        ctx.config.cloudsmiths = Some(vec![CloudSmithConfig {
            organization: Some("acme".to_string()),
            repository: Some("widget".to_string()),
            ..Default::default()
        }]);
        ctx.set_env_source(
            anodizer_core::MapEnvSource::new()
                .with("ANODIZE_CLOUDSMITH_API_BASE", format!("http://{addr}"))
                .with("CLOUDSMITH_TOKEN", "key"),
        );
        let capture = anodizer_core::log::LogCapture::new();
        ctx.with_log_capture(capture.clone());
        let mut evidence = PublishEvidence::new("cloudsmith");
        evidence.extra = encode_cloudsmith_targets(&[CloudsmithTarget {
            org: "acme".to_string(),
            repo: "widget".to_string(),
            filename: "widget_1.0.0_amd64.deb".to_string(),
            slug: Some("slug-1".to_string()),
            uploader: uploader.map(str::to_string),
        }]);
        let result = CloudsmithPublisher::new().rollback(&mut ctx, &evidence);
        let warnings = capture.warn_messages().join("\n");
        match want {
            Want::Absent => {
                result.unwrap_or_else(|e| panic!("{case}: {e:#}"));
            }
            Want::Failed(why) => {
                let err = result.expect_err(case);
                assert!(
                    err.downcast_ref::<anodizer_core::AbsenceUnproven>()
                        .is_none(),
                    "{case}: {err:#}"
                );
                assert!(
                    format!("{err:#}").contains("widget_1.0.0_amd64.deb"),
                    "{case}: {err:#}"
                );
                assert!(warnings.contains(why), "{case}: {warnings}");
            }
            Want::Unproven(why) => {
                let err = result.expect_err(case);
                let unproven = err
                    .downcast_ref::<anodizer_core::AbsenceUnproven>()
                    .unwrap_or_else(|| panic!("{case}: {err:#}"));
                assert_eq!(unproven.targets, ["widget_1.0.0_amd64.deb"], "{case}");
                assert!(warnings.contains(why), "{case}: {warnings}");
            }
        }
        let gets = requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.method == "GET")
            .count();
        assert_eq!(gets > 0, list.is_some(), "{case}: {gets} reads");
    }
}

/// The absence proof reads the package list to its last page: a package
/// listed on page 2 behind a full page 1 keeps the rollback failed, and one
/// on no page is absent after both pages were read.
#[test]
fn a_cloudsmith_absence_proof_reads_the_package_list_past_its_first_page() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use anodizer_core::test_helpers::scripted_responder::{
        ScriptedRoute, spawn_scripted_responder,
    };
    let response = |status: &str, body: &str| -> &'static str {
        Box::leak(
            format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_boxed_str(),
        )
    };
    const PAGE_1: &str =
        "/packages/acme/widget/?query=filename%3Awidget_1.0.0_amd64.deb&page=1&page_size=100";
    const PAGE_2: &str =
        "/packages/acme/widget/?query=filename%3Awidget_1.0.0_amd64.deb&page=2&page_size=100";
    let full_page: String = format!(
        "[{}]",
        (0..PACKAGES_PAGE_SIZE)
            .map(|i| format!(r#"{{"filename":"other_{i}.deb","checksum_md5":"00"}}"#))
            .collect::<Vec<_>>()
            .join(",")
    );
    for (case, page_2, listed) in [
        (
            "listed on page 2",
            r#"[{"filename":"widget_1.0.0_amd64.deb","checksum_md5":"ab"}]"#,
            true,
        ),
        ("on no page", "[]", false),
    ] {
        let (addr, requests) = spawn_scripted_responder(vec![
            ScriptedRoute {
                method: "DELETE",
                path_pattern: "/packages/acme/widget/slug-1/",
                response: response("404 Not Found", ""),
                times: None,
            },
            ScriptedRoute {
                method: "GET",
                path_pattern: PAGE_1,
                response: response("200 OK", &full_page),
                times: None,
            },
            ScriptedRoute {
                method: "GET",
                path_pattern: PAGE_2,
                response: response("200 OK", page_2),
                times: None,
            },
            ScriptedRoute {
                method: "GET",
                path_pattern: "/user/self/",
                response: response("200 OK", r#"{"authenticated":true,"slug":"alice"}"#),
                times: None,
            },
        ]);
        let mut ctx = TestContextBuilder::new().build();
        ctx.config.cloudsmiths = Some(vec![CloudSmithConfig {
            organization: Some("acme".to_string()),
            repository: Some("widget".to_string()),
            ..Default::default()
        }]);
        ctx.set_env_source(
            anodizer_core::MapEnvSource::new()
                .with("ANODIZE_CLOUDSMITH_API_BASE", format!("http://{addr}"))
                .with("CLOUDSMITH_TOKEN", "key"),
        );
        let capture = anodizer_core::log::LogCapture::new();
        ctx.with_log_capture(capture.clone());
        let mut evidence = PublishEvidence::new("cloudsmith");
        evidence.extra = encode_cloudsmith_targets(&[CloudsmithTarget {
            org: "acme".to_string(),
            repo: "widget".to_string(),
            filename: "widget_1.0.0_amd64.deb".to_string(),
            slug: Some("slug-1".to_string()),
            uploader: Some("alice".to_string()),
        }]);
        let result = CloudsmithPublisher::new().rollback(&mut ctx, &evidence);
        if listed {
            let err = result.expect_err(case);
            let warnings = capture.warn_messages().join("\n");
            assert!(
                warnings.contains("still lists widget_1.0.0_amd64.deb"),
                "{case}: {warnings}"
            );
            assert!(
                format!("{err:#}").contains("widget_1.0.0_amd64.deb"),
                "{case}"
            );
        } else {
            result.unwrap_or_else(|e| panic!("{case}: {e:#}"));
        }
        let read = |path: &str| {
            requests
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.method == "GET" && r.path == path)
                .count()
        };
        assert_eq!((read(PAGE_1), read(PAGE_2)), (1, 1), "{case}");
    }
}
