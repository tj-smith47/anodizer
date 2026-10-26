use super::*;
use anodizer_core::config::{
    CrateConfig, PublishConfig, RepositoryConfig, ScoopConfig, StringOrBool,
};
use anodizer_core::test_helpers::TestContextBuilder;
use anodizer_core::{PreflightCheck, PublishEvidence, Publisher, PublisherGroup, ReconcileState};

fn scoop_crate(name: &str) -> CrateConfig {
    CrateConfig {
        name: name.to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        publish: Some(PublishConfig {
            scoop: Some(ScoopConfig {
                repository: Some(RepositoryConfig {
                    owner: Some("acme".to_string()),
                    name: Some("scoop-bucket".to_string()),
                    branch: Some("main".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[test]
fn scoop_publisher_classification() {
    let p = ScoopPublisher::new();
    assert_eq!(p.name(), "scoop");
    assert_eq!(p.group(), PublisherGroup::Manager);
    assert!(!p.required());
    assert_eq!(
        p.rollback_scope_needed(),
        Some("GITHUB_TOKEN contents:write")
    );
}

/// `--crate x` selects only the skip_upload:true entry; an active
/// sibling `y` outside the selection must not keep the publisher live.
#[test]
fn config_fully_inactive_true_when_selected_crate_is_skipped_sibling_active() {
    let mut skipped = scoop_crate("x");
    skipped
        .publish
        .as_mut()
        .unwrap()
        .scoop
        .as_mut()
        .unwrap()
        .skip_upload = Some(StringOrBool::Bool(true));
    let ctx = TestContextBuilder::new()
        .crates(vec![skipped, scoop_crate("y")])
        .selected_crates(vec!["x".to_string()])
        .build();

    assert!(
        ScoopPublisher::new().config_fully_inactive(&ctx),
        "--crate x selects only the skip_upload:true entry; active sibling y is \
         out of scope and must not keep the publisher live"
    );
}

/// Empty `--crate` selection means "all crates" — an active entry with
/// no `--crate` filter applied must keep the publisher live.
#[test]
fn config_fully_inactive_false_with_empty_selection_and_active_entry() {
    let ctx = TestContextBuilder::new()
        .crates(vec![scoop_crate("x")])
        .build();

    assert!(
        !ScoopPublisher::new().config_fully_inactive(&ctx),
        "empty selection means \"all crates\"; an active entry must keep the \
         publisher live"
    );
}

#[test]
fn scoop_preflight_defaults_to_pass() {
    let ctx = TestContextBuilder::new().build();
    let p = ScoopPublisher::new();
    assert!(matches!(
        p.preflight(&ctx).expect("preflight ok"),
        PreflightCheck::Pass
    ));
}

#[test]
fn scoop_rollback_warns_when_no_targets_recorded() {
    let capture = anodizer_core::log::LogCapture::new();
    let mut ctx = TestContextBuilder::new().build();
    ctx.with_log_capture(capture.clone());
    let evidence = PublishEvidence::new("scoop");
    let p = ScoopPublisher::new();
    assert!(p.rollback(&mut ctx, &evidence).is_ok());

    let warns = capture.warn_messages();
    assert!(
        warns.iter().any(|m| m.contains("scoop")
            && m.contains("bucket clone targets")
            && m.contains("verify")),
        "expected captured warn naming publisher + target-noun + 'verify'; got: {warns:?}"
    );
}

#[test]
fn scoop_target_extra_carries_no_secret_material() {
    // Structural check: build evidence with a populated variant and
    // assert (a) no credential-shaped keys appear AND (b) the
    // operator-public shape is preserved. The type system fixes
    // the negative half — the snapshot struct has no token field
    // to end up in.
    let mut e = PublishEvidence::new("scoop");
    e.extra =
        anodizer_core::PublishEvidenceExtra::Scoop(anodizer_core::publish_evidence::ScoopExtra {
            scoop_targets: vec![ScoopTarget {
                pr_url: None,
                target: "demo".into(),
                repo_url: "https://github.com/acme/scoop-bucket.git".into(),
                branch: Some("main".into()),
                token_env_var: Some("SCOOP_BUCKET_TOKEN".into()),
                commit: None,
            }],
        });
    let s = serde_json::to_string(&e).expect("serialize");
    assert!(!s.contains("\"token\":"), "{s}");
    assert!(!s.contains("\"password\":"), "{s}");
    assert!(!s.contains("\"pat\":"), "{s}");
    assert!(!s.contains("\"private_key\":"), "{s}");
    assert!(!s.contains("\"secret\":"), "{s}");
    assert!(!s.contains("\"api_key\":"), "{s}");
    assert!(s.contains("SCOOP_BUCKET_TOKEN"), "{s}");
    assert!(s.contains("\"target\":\"demo\""), "{s}");
    assert!(s.contains("\"branch\":\"main\""), "{s}");
}

#[test]
fn commit_outcome_is_pushed() {
    assert!(
        util::CommitOutcome::Pushed {
            commit: "abc".into()
        }
        .is_pushed()
    );
    assert!(!util::CommitOutcome::NoChanges.is_pushed());
}

#[test]
fn scoop_target_extra_roundtrips() {
    let original = vec![ScoopTarget {
        pr_url: None,
        target: "demo".into(),
        repo_url: "https://github.com/acme/scoop-bucket.git".into(),
        branch: Some("main".into()),
        token_env_var: Some("SCOOP_BUCKET_TOKEN".into()),
        commit: None,
    }];
    let extra =
        anodizer_core::PublishEvidenceExtra::Scoop(anodizer_core::publish_evidence::ScoopExtra {
            scoop_targets: original.clone(),
        });
    let decoded = decode_scoop_targets(&extra);
    assert_eq!(decoded, original);
}

#[test]
fn scoop_effective_publish_crates_implicit_all_when_selection_empty() {
    // Regression test for the `selected_crates = Vec::new()` failure
    // mode: the run path used to iterate the empty Vec and silently
    // skip every configured bucket. The helper now resolves to
    // implicit-all over `publish.scoop`-carrying crates.
    let ctx = TestContextBuilder::new()
        .crates(vec![
            scoop_crate("alpha"),
            scoop_crate("beta"),
            CrateConfig {
                name: "gamma".to_string(),
                path: ".".to_string(),
                tag_template: Some("v{{ .Version }}".to_string()),
                publish: Some(PublishConfig::default()),
                ..Default::default()
            },
        ])
        .build();
    let names =
        crate::publisher_helpers::effective_publish_crates(&ctx, is_scoop_per_crate_configured);
    assert_eq!(names, vec!["alpha".to_string(), "beta".to_string()]);
}

#[test]
fn scoop_effective_publish_crates_honors_non_empty_selection() {
    let ctx = TestContextBuilder::new()
        .crates(vec![scoop_crate("alpha"), scoop_crate("beta")])
        .selected_crates(vec!["beta".to_string()])
        .build();
    let names =
        crate::publisher_helpers::effective_publish_crates(&ctx, is_scoop_per_crate_configured);
    assert_eq!(names, vec!["beta".to_string()]);
}

#[test]
fn scoop_rollback_dedups_shared_bucket() {
    // One push recorded twice (a carried row joined with a re-run's)
    // is reverted once. Mirror of homebrew_rollback_dedups_shared_tap.
    let targets = vec![
        ScoopTarget {
            pr_url: None,
            target: "alpha".into(),
            repo_url: "https://github.com/acme/scoop-bucket.git".into(),
            branch: Some("main".into()),
            token_env_var: Some("SCOOP_BUCKET_TOKEN".into()),
            commit: None,
        },
        ScoopTarget {
            pr_url: None,
            target: "beta".into(),
            repo_url: "https://github.com/acme/scoop-bucket.git".into(),
            branch: Some("main".into()),
            token_env_var: Some("SCOOP_BUCKET_TOKEN".into()),
            commit: None,
        },
    ];
    let unique = dedup_scoop_targets(&targets);
    assert_eq!(unique.len(), 1);
    assert_eq!(unique[0].target, "alpha");
}

// Log-message helpers — the operator-facing log strings the publisher
// emits at each boundary.

#[test]
fn run_per_crate_start_message_names_crate() {
    let msg = run_per_crate_start_message("demo");
    assert!(msg.starts_with("starting per-crate scoop publish"), "{msg}");
    assert!(msg.contains("'demo'"), "{msg}");
}

#[test]
fn run_done_message_reports_considered_count() {
    let msg = crate::publisher_helpers::run_done_message("scoop", 2);
    assert!(msg.starts_with("finished scoop publish"), "{msg}");
    assert!(msg.contains("2 configured crates considered"), "{msg}");
}

#[test]
fn run_no_eligible_crates_warning_names_remediation() {
    let msg = crate::publisher_helpers::run_no_eligible_crates_warning("scoop", 5);
    assert!(msg.starts_with("scoop publisher registered"), "{msg}");
    assert!(msg.contains("0 of 5 effective"), "{msg}");
    assert!(msg.contains("nothing pushed"), "{msg}");
    assert!(msg.contains("--crate"), "{msg}");
    assert!(msg.contains("--all"), "{msg}");
}

/// The no-eligible-crates warning must fire only when the iteration
/// loop's configured-predicate filtered every selected crate out — NOT
/// when `publish_to_scoop` returned `Ok(false)` because of dry-run /
/// skip_upload short-circuits.
#[test]
fn should_warn_no_eligible_only_fires_when_predicate_filtered_everything() {
    // Dry-run with one configured crate: `processed` increments on
    // crate-entry (1), so warning must not fire.
    assert!(!should_warn_no_eligible(1, 1));
    // True positive: none configured.
    assert!(should_warn_no_eligible(0, 3));
    // Empty selection → no warning.
    assert!(!should_warn_no_eligible(0, 0));
    // Partial-skip → no warning.
    assert!(!should_warn_no_eligible(1, 3));
}

/// Run the publisher end-to-end in dry-run mode against a context that
/// selects a scoop-configured crate. Verifies the run path is wired
/// (returns Ok). The bug-1 regression is anchored by
/// `should_warn_no_eligible_only_fires_when_predicate_filtered_everything`.
#[test]
fn scoop_publisher_run_dry_run_returns_ok() {
    let repo = crate::testing::hermetic_tagged_repo();
    let mut ctx = TestContextBuilder::new()
        .crates(vec![scoop_crate("demo")])
        .selected_crates(vec!["demo".to_string()])
        .dry_run(true)
        .project_root(repo.path().to_path_buf())
        .build();
    let p = ScoopPublisher::new();
    let evidence = p.run(&mut ctx).expect("dry-run publisher.run");
    // dry-run publish_to_scoop returns false (no actual push), so
    // evidence.extra will be empty — the run path must not error.
    let _ = decode_scoop_targets(&evidence.extra);
}

/// When the publisher is registered (a crate has a scoop block) but the
/// selected-crates filter excludes every scoop-configured crate, the run
/// path must still return Ok and record no targets.
#[test]
fn scoop_publisher_run_no_eligible_crates_returns_empty_evidence() {
    let mut ctx = TestContextBuilder::new()
        .crates(vec![
            scoop_crate("demo"),
            CrateConfig {
                name: "other".to_string(),
                path: ".".to_string(),
                tag_template: Some("v{{ .Version }}".to_string()),
                publish: Some(PublishConfig::default()),
                ..Default::default()
            },
        ])
        // Select only the non-scoop crate — publisher registered but
        // run path will iterate zero scoop-configured crates.
        .selected_crates(vec!["other".to_string()])
        .dry_run(true)
        .build();
    let p = ScoopPublisher::new();
    let evidence = p.run(&mut ctx).expect("publisher.run ok");
    assert!(
        evidence.primary_ref.is_none(),
        "no scoop-eligible crate selected, primary_ref must be unset"
    );
    let targets = decode_scoop_targets(&evidence.extra);
    assert!(
        targets.is_empty(),
        "no scoop-eligible crate selected, targets must be empty"
    );
}

#[test]
fn scoop_publisher_visible_work_contract() {
    use crate::testing::assert_publisher_visible_work_contract;
    let repo = crate::testing::hermetic_tagged_repo();
    let mut ctx = TestContextBuilder::new()
        .crates(vec![scoop_crate("demo")])
        .selected_crates(vec!["demo".to_string()])
        .dry_run(true)
        .project_root(repo.path().to_path_buf())
        .build();
    let p = ScoopPublisher::new();
    assert_publisher_visible_work_contract(&p, &mut ctx);
}

/// Building a scoop bucket manifest for a Windows artifact whose `sha256`
/// metadata is empty must bail with an actionable error. Defaulting to
/// `""` would emit a manifest with `architecture.hash: ""`, which
/// `scoop install` rejects (the verify step fails before the download
/// even begins). The bail message must name the publisher, the field,
/// and the offending artifact.
#[test]
fn scoop_sha256_empty_metadata_bails_with_actionable_error() {
    use anodizer_core::artifact::{Artifact, ArtifactKind};
    use anodizer_core::log::{StageLogger, Verbosity};
    let mut ctx = TestContextBuilder::new()
        .crates(vec![scoop_crate("demo")])
        .build();
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        path: std::path::PathBuf::from("/tmp/demo-windows-amd64.zip"),
        name: "demo-windows-amd64.zip".to_string(),
        target: Some("x86_64-pc-windows-msvc".to_string()),
        crate_name: "demo".to_string(),
        metadata: {
            let mut m = std::collections::HashMap::new();
            m.insert("url".to_string(), "https://example.com/x.zip".to_string());
            // sha256 deliberately missing.
            m
        },
        size: None,
    });
    let log = StageLogger::new("publish", Verbosity::Quiet);
    let err =
        super::publish_to_scoop(&mut ctx, "demo", &log).expect_err("missing sha256 must bail");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("scoop:") && msg.contains("sha256"),
        "error must name publisher + field; got: {msg}"
    );
    assert!(
        msg.contains("demo-windows-amd64.zip"),
        "error must name the offending artifact; got: {msg}"
    );
    assert!(
        msg.contains("dist/artifacts.json") || msg.contains("re-run"),
        "error must include a next-step hint; got: {msg}"
    );
}

#[test]
fn scoop_reconcile_pr_disabled_returns_absent() {
    let mut ctx = TestContextBuilder::new()
        .crates(vec![scoop_crate("x")])
        .build();
    let state = ScoopPublisher::new()
        .reconcile(&mut ctx)
        .expect("reconcile ok");
    assert!(
        matches!(state, ReconcileState::Absent),
        "a direct bucket push (no pull_request.enabled) is idempotent and must \
         never be reported Complete: {state:?}"
    );
}

#[test]
fn scoop_reconcile_no_active_entries_returns_absent() {
    let mut ctx = TestContextBuilder::new().build();
    let state = ScoopPublisher::new()
        .reconcile(&mut ctx)
        .expect("reconcile ok");
    assert!(matches!(state, ReconcileState::Absent));
}

fn scoop_crate_with(name: &str, repo: RepositoryConfig, manifest: Option<&str>) -> CrateConfig {
    CrateConfig {
        name: name.to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        publish: Some(PublishConfig {
            scoop: Some(ScoopConfig {
                repository: Some(repo),
                name: manifest.map(str::to_string),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn reconcile_target(ctx: &Context, crate_name: &str) -> Option<crate::util::PrReconcileTarget> {
    let log = anodizer_core::log::StageLogger::new("scoop", anodizer_core::log::Verbosity::Quiet);
    build_scoop_reconcile_target(ctx, crate_name, &log).expect("builder ok")
}

#[test]
fn build_scoop_reconcile_target_probes_the_pull_request_base_not_the_fork() {
    let repo = RepositoryConfig {
        owner: Some("acme".to_string()),
        name: Some("scoop-bucket".to_string()),
        pull_request: Some(anodizer_core::config::PullRequestConfig {
            enabled: Some(true),
            base: Some(anodizer_core::config::PullRequestBaseConfig {
                owner: Some("upstream-org".to_string()),
                name: Some("upstream-bucket".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let ctx = TestContextBuilder::new()
        .crates(vec![scoop_crate_with("x", repo, None)])
        .build();
    let t = reconcile_target(&ctx, "x").expect("target built");
    // Probing the fork would find no open PR and re-submit a duplicate, so the
    // base coords are the part of the probe that matters.
    assert_eq!(t.upstream_owner, "upstream-org");
    assert_eq!(t.upstream_repo, "upstream-bucket");
}

#[test]
fn build_scoop_reconcile_target_falls_back_to_the_fork_when_no_base_is_set() {
    let repo = RepositoryConfig {
        owner: Some("acme".to_string()),
        name: Some("scoop-bucket".to_string()),
        ..Default::default()
    };
    let ctx = TestContextBuilder::new()
        .crates(vec![scoop_crate_with("x", repo, None)])
        .build();
    let t = reconcile_target(&ctx, "x").expect("target built");
    assert_eq!(t.upstream_owner, "acme");
    assert_eq!(t.upstream_repo, "scoop-bucket");
}

#[test]
fn build_scoop_reconcile_target_title_is_sourced_from_the_submitter() {
    let repo = RepositoryConfig {
        owner: Some("acme".to_string()),
        name: Some("scoop-bucket".to_string()),
        ..Default::default()
    };
    let ctx = TestContextBuilder::new()
        .crates(vec![scoop_crate_with("x", repo, None)])
        .build();
    let t = reconcile_target(&ctx, "x").expect("target built");
    // A probe that re-derives the title drifts silently from the submitter and
    // reports Complete for a PR that was never opened.
    assert_eq!(
        t.title,
        crate::scoop::publish::pr_title(&t.package, &t.version)
    );
}

#[test]
fn build_scoop_reconcile_target_defaults_package_to_the_crate_name() {
    let repo = RepositoryConfig {
        owner: Some("acme".to_string()),
        name: Some("scoop-bucket".to_string()),
        ..Default::default()
    };
    let ctx = TestContextBuilder::new()
        .crates(vec![scoop_crate_with("mytool", repo, None)])
        .build();
    assert_eq!(
        reconcile_target(&ctx, "mytool").expect("target").package,
        "mytool"
    );
}

#[test]
fn build_scoop_reconcile_target_renders_a_templated_manifest_name() {
    let repo = RepositoryConfig {
        owner: Some("acme".to_string()),
        name: Some("scoop-bucket".to_string()),
        ..Default::default()
    };
    let ctx = TestContextBuilder::new()
        .crates(vec![scoop_crate_with(
            "x",
            repo,
            Some("{{ .ProjectName }}-cli"),
        )])
        .build();
    let t = reconcile_target(&ctx, "x").expect("target built");
    assert!(
        !t.package.contains("{{"),
        "manifest name must be rendered, not passed through raw: {}",
        t.package
    );
    assert!(t.package.ends_with("-cli"), "got {}", t.package);
}

#[test]
fn build_scoop_reconcile_target_without_a_repository_is_none() {
    let crate_cfg = CrateConfig {
        name: "x".to_string(),
        path: ".".to_string(),
        publish: Some(PublishConfig {
            scoop: Some(ScoopConfig::default()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let ctx = TestContextBuilder::new().crates(vec![crate_cfg]).build();
    assert!(
        reconcile_target(&ctx, "x").is_none(),
        "no owner/name means no probe coordinates; run() owns the diagnostics"
    );
}

/// A crate whose `repository:` names no owner/name disqualifies itself only:
/// the crate after it in the same run still reaches its publish path.
#[test]
fn missing_repository_skips_the_entry_and_keeps_the_next_one() {
    let mut broken = scoop_crate("alpha");
    broken
        .publish
        .as_mut()
        .unwrap()
        .scoop
        .as_mut()
        .unwrap()
        .repository = None;
    let scope_repo = crate::testing::hermetic_tagged_repo();
    let mut ctx = TestContextBuilder::new()
        .crates(vec![broken, scoop_crate("beta")])
        .dry_run(true)
        .project_root(scope_repo.path().to_path_buf())
        .build();
    let (_log, capture) = anodizer_core::log::StageLogger::with_capture(
        "publish",
        anodizer_core::log::Verbosity::Normal,
    );
    ctx.with_log_capture(capture.clone());

    ScoopPublisher::new()
        .run(&mut ctx)
        .expect("a repository-less entry must not fail the publisher");
    assert!(
        ctx.pending_outcome.is_none(),
        "a dry run that would publish the next entry reads as landed, not skipped: {:?}",
        ctx.pending_outcome
    );

    let events = ctx.skip_memento.snapshot();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].stage, "scoop");
    assert_eq!(events[0].label, "alpha");
    assert_eq!(events[0].reason, "repository.name is not set");
    let logged: String = capture
        .all_messages()
        .into_iter()
        .map(|(_, m)| m)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        logged.contains("would update Scoop bucket"),
        "the entry after the skipped one must still run; got: {logged}"
    );
}

#[test]
fn a_bucket_on_an_enterprise_host_is_searched_through_the_configured_api_in_every_config_mode() {
    use crate::enterprise_host_tests::{ENTERPRISE_API, enterprise_ctx};
    let bucket = RepositoryConfig {
        owner: Some("acme".to_string()),
        name: Some("scoop-bucket".to_string()),
        ..Default::default()
    };
    for mode in anodizer_core::test_helpers::tag_families::SCOPE_MODES {
        let (_repo, ctx) = enterprise_ctx(mode, |c| {
            c.publish = scoop_crate_with(&c.name, bucket.clone(), None).publish;
        });
        let t = reconcile_target(&ctx, "app").expect("target built");
        assert_eq!(t.api_base, ENTERPRISE_API, "mode {mode}");
    }
}

/// A scoop on an Enterprise host is cloned, pushed to and asked for its
/// pull request on that host: every request of the publish names it, and
/// the `ANODIZER_GITHUB_API_BASE` host gets none.
#[cfg(unix)]
#[test]
#[serial_test::serial(path_env)]
fn every_request_of_a_bucket_publish_on_an_enterprise_host_reaches_that_host_in_every_config_mode()
{
    use crate::enterprise_host_tests::{
        assert_every_request_reached_the_forge, forge_ctx, pull_request_routes,
    };
    use anodizer_core::test_helpers::git_forge::spawn_git_forge;
    let tools = anodizer_core::test_helpers::fake_tool::FakeToolDir::new();
    tools.tool("gh").exit(1).install();
    let _path = tools.activate();
    let _offline = anodizer_core::test_helpers::network_guard::offline_process();
    for mode in anodizer_core::test_helpers::tag_families::SCOPE_MODES {
        let forge = spawn_git_forge(
            &[
                ("acme/scoop-bucket", "main"),
                ("upstream/scoop-bucket", "main"),
            ],
            pull_request_routes,
        );
        let (hook, hook_log) =
            anodizer_core::test_helpers::scripted_responder::spawn_scripted_responder(vec![]);
        let (_repo, mut ctx) = forge_ctx(mode, &forge, hook, |c| {
            let repo = anodizer_core::config::RepositoryConfig {
                owner: Some("acme".to_string()),
                name: Some("scoop-bucket".to_string()),
                branch: Some("main".to_string()),
                token: Some("ghp_test".to_string()),
                pull_request: Some(anodizer_core::config::PullRequestConfig {
                    enabled: Some(true),
                    base: Some(anodizer_core::config::PullRequestBaseConfig {
                        owner: Some("upstream".to_string()),
                        name: Some("scoop-bucket".to_string()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            };
            c.publish = scoop_crate_with(&c.name, repo, None).publish;
        });
        let log =
            anodizer_core::log::StageLogger::new("scoop", anodizer_core::log::Verbosity::Quiet);
        let pushed = super::publish_to_scoop(&mut ctx, "app", &log)
            .unwrap_or_else(|e| panic!("mode {mode}: {e:#}"));
        assert!(pushed, "mode {mode}");
        assert_every_request_reached_the_forge(&forge, &hook_log, mode);
    }
}
