use super::*;
use anodizer_core::config::{
    CrateConfig, KrewConfig, PublishConfig, RepositoryConfig, StringOrBool,
};
use anodizer_core::test_helpers::TestContextBuilder;
use anodizer_core::{PreflightCheck, PublishEvidence, Publisher, PublisherGroup};

fn krew_crate(name: &str) -> CrateConfig {
    CrateConfig {
        name: name.to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        publish: Some(PublishConfig {
            krew: Some(KrewConfig {
                repository: Some(RepositoryConfig {
                    owner: Some("acme".to_string()),
                    name: Some("krew-index-fork".to_string()),
                    ..Default::default()
                }),
                short_description: Some("a kubectl plugin".to_string()),
                description: Some("a kubectl plugin".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[test]
fn krew_publisher_classification() {
    let p = KrewPublisher::new();
    assert_eq!(p.name(), "krew");
    assert_eq!(p.group(), PublisherGroup::Manager);
    assert!(!p.required());
    assert_eq!(
        p.rollback_scope_needed(),
        Some("GITHUB_TOKEN pull_request:write")
    );
}

/// `--crate x` selects only the skip:true entry; an active sibling `y`
/// outside the selection must not keep the publisher live.
#[test]
fn config_fully_inactive_true_when_selected_crate_is_skipped_sibling_active() {
    let mut skipped = krew_crate("x");
    skipped
        .publish
        .as_mut()
        .unwrap()
        .krew
        .as_mut()
        .unwrap()
        .skip = Some(StringOrBool::Bool(true));
    let ctx = TestContextBuilder::new()
        .crates(vec![skipped, krew_crate("y")])
        .selected_crates(vec!["x".to_string()])
        .build();

    assert!(
        KrewPublisher::new().config_fully_inactive(&ctx),
        "--crate x selects only the skip:true entry; active sibling y is out of \
             scope and must not keep the publisher live"
    );
}

/// Empty `--crate` selection means "all crates" — an active entry with
/// no `--crate` filter applied must keep the publisher live.
#[test]
fn config_fully_inactive_false_with_empty_selection_and_active_entry() {
    let ctx = TestContextBuilder::new()
        .crates(vec![krew_crate("x")])
        .build();

    assert!(
        !KrewPublisher::new().config_fully_inactive(&ctx),
        "empty selection means \"all crates\"; an active entry must keep the \
             publisher live"
    );
}

#[test]
fn krew_reconcile_no_active_entries_returns_absent() {
    let mut ctx = TestContextBuilder::new().build();

    let state = KrewPublisher::new()
        .reconcile(&mut ctx)
        .expect("reconcile ok");

    assert!(matches!(state, anodizer_core::ReconcileState::Absent));
}

#[test]
fn krew_preflight_defaults_to_pass() {
    let ctx = TestContextBuilder::new().build();
    let p = KrewPublisher::new();
    assert!(matches!(
        p.preflight(&ctx).expect("preflight ok"),
        PreflightCheck::Pass
    ));
}

#[test]
fn krew_rollback_warns_when_no_targets_recorded() {
    let capture = anodizer_core::log::LogCapture::new();
    let mut ctx = TestContextBuilder::new().build();
    ctx.with_log_capture(capture.clone());
    let evidence = PublishEvidence::new("krew");
    let p = KrewPublisher::new();
    assert!(p.rollback(&mut ctx, &evidence).is_ok());

    let warns = capture.warn_messages();
    assert!(
        warns
            .iter()
            .any(|m| m.contains("krew") && m.contains("PR targets") && m.contains("verify")),
        "expected captured warn naming publisher + target-noun + 'verify'; got: {warns:?}"
    );
}

/// Rollback with a recorded target but NO token resolvable from the
/// env: the per-target loop must warn (naming the target + the env
/// var it tried) and `continue` WITHOUT making any network call —
/// then complete `Ok(())`, emitting the all-zero summary. Tests the
/// no-token skip arm that protects against firing a credential-less
/// GitHub API request.
#[test]
fn krew_rollback_warns_and_skips_target_when_no_token_resolvable() {
    let capture = anodizer_core::log::LogCapture::new();
    // A sealed (closed, empty) env source carries NONE of
    // KREW_INDEX_TOKEN / ANODIZER_GITHUB_TOKEN / GITHUB_TOKEN, so
    // resolve_token yields None and the target is skipped before any
    // api.github.com request.
    let mut ctx = TestContextBuilder::new().sealed_env().build();
    ctx.with_log_capture(capture.clone());
    let mut evidence = PublishEvidence::new("krew");
    evidence.extra =
        anodizer_core::PublishEvidenceExtra::Krew(anodizer_core::publish_evidence::KrewExtra {
            krew_targets: vec![KrewPrTarget {
                pr_url: None,
                target: "demo".into(),
                upstream_owner: "kubernetes-sigs".into(),
                upstream_repo: "krew-index".into(),
                fork_owner: "acme".into(),
                branch: "demo-v1.2.3".into(),
                token_env_var: Some("KREW_INDEX_TOKEN".into()),
            }],
        });
    let p = KrewPublisher::new();
    let err = p
        .rollback(&mut ctx, &evidence)
        .expect_err("a PR left open for want of a token fails the row");
    assert!(
        format!("{err:#}").starts_with("krew rollback left 1 target in place: demo; "),
        "{err:#}"
    );

    let warns = capture.warn_messages();
    assert!(
        warns.iter().any(|m| m.contains("no krew token resolvable")
            && m.contains("demo")
            && m.contains("KREW_INDEX_TOKEN")),
        "expected a no-token warn naming the target + env var; got: {warns:?}"
    );
    // No PR was queried or closed, and the target counts as failed.
    let all = capture.all_messages();
    assert!(
        all.iter().any(|(_, m)| m
            == "krew rollback closed 0 pull requests, 0 pull requests already closed, 0 pull requests left in place by design, 1 failure"),
        "no-token skip must count the target failed; got: {all:?}"
    );
}

#[test]
fn krew_target_extra_roundtrips() {
    let original = vec![KrewPrTarget {
        pr_url: None,
        target: "demo".into(),
        upstream_owner: "kubernetes-sigs".into(),
        upstream_repo: "krew-index".into(),
        fork_owner: "acme".into(),
        branch: "demo-v1.2.3".into(),
        token_env_var: Some("KREW_INDEX_TOKEN".into()),
    }];
    let extra =
        anodizer_core::PublishEvidenceExtra::Krew(anodizer_core::publish_evidence::KrewExtra {
            krew_targets: original.clone(),
        });
    let decoded = decode_krew_targets(&extra);
    assert_eq!(decoded, original);
}

#[test]
fn krew_target_extra_carries_no_secret_material() {
    // Structural check: build a typed-variant evidence and assert
    // (a) no credential-shaped keys appear AND (b) the
    // operator-public PR coordinates are preserved.
    let mut e = anodizer_core::PublishEvidence::new("krew");
    e.extra =
        anodizer_core::PublishEvidenceExtra::Krew(anodizer_core::publish_evidence::KrewExtra {
            krew_targets: vec![KrewPrTarget {
                pr_url: None,
                target: "demo".into(),
                upstream_owner: "kubernetes-sigs".into(),
                upstream_repo: "krew-index".into(),
                fork_owner: "acme".into(),
                branch: "demo-v1.2.3".into(),
                token_env_var: Some("KREW_INDEX_TOKEN".into()),
            }],
        });
    let s = serde_json::to_string(&e).expect("serialize");
    assert!(!s.contains("\"token\":"), "{s}");
    assert!(!s.contains("\"password\":"), "{s}");
    assert!(!s.contains("\"pat\":"), "{s}");
    assert!(!s.contains("\"private_key\":"), "{s}");
    assert!(!s.contains("\"secret\":"), "{s}");
    assert!(!s.contains("\"api_key\":"), "{s}");
    assert!(s.contains("KREW_INDEX_TOKEN"), "{s}");
    assert!(s.contains("\"upstream_owner\":\"kubernetes-sigs\""), "{s}");
    assert!(s.contains("\"upstream_repo\":\"krew-index\""), "{s}");
    assert!(s.contains("\"fork_owner\":\"acme\""), "{s}");
}

#[test]
fn krew_effective_publish_crates_implicit_all_when_selection_empty() {
    // Regression test for the `selected_crates = Vec::new()` failure
    // mode: the run path used to iterate the empty Vec and silently
    // skip every configured krew plugin. The helper now resolves to
    // implicit-all over `publish.krew`-carrying crates.
    let ctx = TestContextBuilder::new()
        .crates(vec![
            krew_crate("alpha"),
            krew_crate("beta"),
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
        crate::publisher_helpers::effective_publish_crates(&ctx, is_krew_per_crate_configured);
    assert_eq!(names, vec!["alpha".to_string(), "beta".to_string()]);
}

#[test]
fn krew_effective_publish_crates_honors_non_empty_selection() {
    let ctx = TestContextBuilder::new()
        .crates(vec![krew_crate("alpha"), krew_crate("beta")])
        .selected_crates(vec!["beta".to_string()])
        .build();
    let names =
        crate::publisher_helpers::effective_publish_crates(&ctx, is_krew_per_crate_configured);
    assert_eq!(names, vec!["beta".to_string()]);
}

#[test]
fn krew_collect_run_targets_uses_default_upstream() {
    let ctx = TestContextBuilder::new()
        .crates(vec![krew_crate("demo")])
        .build();
    let target = collect_krew_target(&ctx, "demo", &ctx.logger("publish"))
        .expect("render ok")
        .expect("target");
    assert_eq!(target.target, "demo");
    assert_eq!(target.upstream_owner, "kubernetes-sigs");
    assert_eq!(target.upstream_repo, "krew-index");
    assert_eq!(target.fork_owner, "acme");
    assert!(
        target.branch.starts_with("demo-v"),
        "branch: {}",
        target.branch
    );
}

#[test]
fn krew_collect_run_targets_honors_pull_request_base_override() {
    use anodizer_core::config::{PullRequestBaseConfig, PullRequestConfig};
    let mut c = krew_crate("demo");
    if let Some(p) = c.publish.as_mut()
        && let Some(k) = p.krew.as_mut()
        && let Some(r) = k.repository.as_mut()
    {
        r.pull_request = Some(PullRequestConfig {
            enabled: Some(true),
            base: Some(PullRequestBaseConfig {
                owner: Some("custom-org".to_string()),
                name: Some("custom-index".to_string()),
                branch: None,
            }),
            draft: None,
            body: None,
            token: None,
        });
    }
    let ctx = TestContextBuilder::new().crates(vec![c]).build();
    let target = collect_krew_target(&ctx, "demo", &ctx.logger("publish"))
        .expect("render ok")
        .expect("target");
    assert_eq!(target.upstream_owner, "custom-org");
    assert_eq!(target.upstream_repo, "custom-index");
}

// Log-message helpers — the operator-facing log strings the publisher
// emits at each boundary.

#[test]
fn run_per_crate_start_message_names_crate() {
    let msg = run_per_crate_start_message("demo");
    assert!(msg.starts_with("starting per-crate krew publish"), "{msg}");
    assert!(msg.contains("'demo'"), "{msg}");
}

#[test]
fn run_done_message_reports_considered_count() {
    let msg = crate::publisher_helpers::run_done_message("krew", 2);
    assert!(msg.starts_with("finished krew publish"), "{msg}");
    assert!(msg.contains("2 configured crates considered"), "{msg}");
}

#[test]
fn run_no_eligible_crates_warning_names_remediation() {
    let msg = crate::publisher_helpers::run_no_eligible_crates_warning("krew", 5);
    assert!(msg.starts_with("krew publisher registered"), "{msg}");
    assert!(msg.contains("0 of 5 effective"), "{msg}");
    assert!(msg.contains("nothing pushed"), "{msg}");
    assert!(msg.contains("--crate"), "{msg}");
    assert!(msg.contains("--all"), "{msg}");
}

/// The no-eligible-crates warning must fire only when the iteration
/// loop's configured-predicate filtered every selected crate out, and
/// stay silent when the publish path was reached successfully.
#[test]
fn should_warn_no_eligible_only_fires_when_predicate_filtered_everything() {
    // One configured crate reached the publish path → no warning.
    assert!(!should_warn_no_eligible(1, 1));
    // True positive: none configured.
    assert!(should_warn_no_eligible(0, 3));
    // Empty selection → no warning.
    assert!(!should_warn_no_eligible(0, 0));
    // Partial-skip → no warning.
    assert!(!should_warn_no_eligible(1, 3));
}

/// Run the publisher end-to-end in dry-run mode against a context that
/// selects a krew-configured crate. Verifies the run path is wired
/// (returns Ok). The log lines are written to stderr and asserted
/// indirectly via the helper-string tests above.
#[test]
fn krew_publisher_run_dry_run_returns_ok() {
    let repo = crate::testing::hermetic_tagged_repo();
    let mut ctx = TestContextBuilder::new()
        .crates(vec![krew_crate("demo")])
        .selected_crates(vec!["demo".to_string()])
        .dry_run(true)
        .project_root(repo.path().to_path_buf())
        .build();
    let p = KrewPublisher::new();
    let evidence = p.run(&mut ctx).expect("dry-run publisher.run");
    // dry-run publish_to_krew short-circuits before branch push; no actual
    // push occurred so evidence.extra must be empty (no phantom targets).
    let targets = decode_krew_targets(&evidence.extra);
    assert!(
        targets.is_empty(),
        "dry-run must not record rollback targets: {targets:?}"
    );
}

/// When the publisher is registered (a crate has a krew block) but the
/// selected-crates filter excludes every krew-configured crate, the run
/// path must still return Ok and the processed count is zero.
#[test]
fn krew_publisher_run_no_eligible_crates_returns_ok() {
    let mut ctx = TestContextBuilder::new()
        .crates(vec![
            krew_crate("demo"),
            CrateConfig {
                name: "other".to_string(),
                path: ".".to_string(),
                tag_template: Some("v{{ .Version }}".to_string()),
                publish: Some(PublishConfig::default()),
                ..Default::default()
            },
        ])
        // Select only the non-krew crate — publisher registered but
        // run path will iterate zero krew-configured crates.
        .selected_crates(vec!["other".to_string()])
        .dry_run(true)
        .build();
    let p = KrewPublisher::new();
    // Must return Ok even when no krew-configured crate is selected.
    p.run(&mut ctx).expect("publisher.run ok");
}

/// Implicit-all selection (empty `selected_crates`) + dry-run must
/// produce empty evidence. The implicit-all path resolves through
/// `effective_publish_crates` to every krew-configured crate, so this
/// checks the gate where phantom rollback targets used to leak.
#[test]
fn test_publish_to_krew_dry_run_implicit_all_produces_empty_evidence() {
    let repo = crate::testing::hermetic_tagged_repo();
    let mut ctx = TestContextBuilder::new()
        .crates(vec![krew_crate("demo"), krew_crate("other")])
        // No selected_crates → implicit-all resolves to both krew crates.
        .dry_run(true)
        .project_root(repo.path().to_path_buf())
        .build();
    let p = KrewPublisher::new();
    let evidence = p.run(&mut ctx).expect("dry-run implicit-all publisher.run");
    let targets = decode_krew_targets(&evidence.extra);
    assert!(
        targets.is_empty(),
        "dry-run + implicit-all must not record rollback targets: {targets:?}"
    );
}

/// skip_upload path must produce empty evidence — no branch push occurred.
#[test]
fn krew_publisher_run_skip_upload_produces_empty_evidence() {
    let mut crate_with_skip = krew_crate("demo");
    if let Some(ref mut publish) = crate_with_skip.publish
        && let Some(ref mut krew) = publish.krew
    {
        krew.skip_upload = Some(StringOrBool::Bool(true));
    }
    let repo = crate::testing::hermetic_tagged_repo();
    let mut ctx = TestContextBuilder::new()
        .crates(vec![crate_with_skip])
        .selected_crates(vec!["demo".to_string()])
        .project_root(repo.path().to_path_buf())
        .build();
    let p = KrewPublisher::new();
    let evidence = p.run(&mut ctx).expect("skip_upload publisher.run");
    let targets = decode_krew_targets(&evidence.extra);
    assert!(
        targets.is_empty(),
        "skip_upload must not record rollback targets: {targets:?}"
    );
}

#[test]
fn krew_publisher_visible_work_contract() {
    use crate::testing::assert_publisher_visible_work_contract;
    let repo = crate::testing::hermetic_tagged_repo();
    let mut ctx = TestContextBuilder::new()
        .crates(vec![krew_crate("demo")])
        .selected_crates(vec!["demo".to_string()])
        .dry_run(true)
        .project_root(repo.path().to_path_buf())
        .build();
    let p = KrewPublisher::new();
    assert_publisher_visible_work_contract(&p, &mut ctx);
}

/// Building a krew plugin manifest for an artifact whose `sha256`
/// metadata is empty must bail with an actionable error. Defaulting
/// to `""` would embed an empty `sha256:` field in the rendered
/// manifest, which krew's `addURIAndSha` validator rejects at
/// install time. The bail message must name the publisher, the
/// field, the offending artifact context, and a next-step hint.
#[test]
fn krew_sha256_empty_metadata_bails_with_actionable_error() {
    use anodizer_core::artifact::{Artifact, ArtifactKind};
    use anodizer_core::config::{Config, CrateConfig, KrewConfig, PublishConfig, RepositoryConfig};
    use anodizer_core::context::{Context, ContextOptions};
    use anodizer_core::log::{StageLogger, Verbosity};
    let config = Config {
        crates: vec![CrateConfig {
            name: "mytool".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            publish: Some(PublishConfig {
                krew: Some(KrewConfig {
                    repository: Some(RepositoryConfig {
                        owner: Some("acme".to_string()),
                        name: Some("krew-index-fork".to_string()),
                        ..Default::default()
                    }),
                    short_description: Some("a kubectl plugin".to_string()),
                    description: Some("a kubectl plugin".to_string()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        path: std::path::PathBuf::from("/tmp/mytool-linux-amd64.tar.gz"),
        name: "mytool-linux-amd64.tar.gz".to_string(),
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "mytool".to_string(),
        metadata: {
            let mut m = std::collections::HashMap::new();
            m.insert(
                "url".to_string(),
                "https://example.com/mytool-linux-amd64.tar.gz".to_string(),
            );
            m.insert("extra_binaries".to_string(), "mytool".to_string());
            m
        },
        size: None,
    });
    let log = StageLogger::new("publish", Verbosity::Quiet);
    let err = publish_to_krew(&mut ctx, "mytool", &log).expect_err("missing sha256 must bail");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("missing sha256 metadata"),
        "error must mention missing sha256; got: {msg}"
    );
    assert!(
        msg.contains("mytool"),
        "error must name the offending crate; got: {msg}"
    );
    assert!(
        msg.contains("checksum stage"),
        "error must mention the checksum stage; got: {msg}"
    );
}

/// The krew `short_description` gate intentionally bails only when BOTH
/// `short_description` AND the effective description (including the
/// Cargo.toml-derived one) are empty. A crate with no `short_description`
/// but a Cargo.toml `package.description` must get PAST the gate (and the
/// short_description fall back to that description), failing later on the
/// missing artifact/sha256 — never on "short_description is not set".
#[test]
fn krew_short_description_falls_back_to_cargo_toml_description() {
    use anodizer_core::config::Config;
    use anodizer_core::context::{Context, ContextOptions};
    use anodizer_core::log::{StageLogger, Verbosity};

    let tmp = tempfile::tempdir().unwrap();
    let crate_dir = tmp.path().join("mytool");
    std::fs::create_dir_all(&crate_dir).unwrap();
    std::fs::write(
        crate_dir.join("Cargo.toml"),
        "[package]\nname = \"mytool\"\ndescription = \"a derived kubectl plugin\"\n",
    )
    .unwrap();

    let mut config = Config {
        crates: vec![CrateConfig {
            name: "mytool".to_string(),
            path: "mytool".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            publish: Some(PublishConfig {
                krew: Some(KrewConfig {
                    repository: Some(RepositoryConfig {
                        owner: Some("acme".to_string()),
                        name: Some("krew-index-fork".to_string()),
                        ..Default::default()
                    }),
                    // No short_description AND no description here — both
                    // must come from the crate's Cargo.toml.
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }],
        ..Default::default()
    };
    config.populate_derived_metadata(tmp.path());

    let mut ctx = Context::new(config, ContextOptions::default());
    // The PR flow resolves the GitHub REST base from the env source; a dead
    // loopback port keeps a downstream failure that stops firing off
    // github.com.
    ctx.set_env_source(
        anodizer_core::MapEnvSource::new().with("ANODIZER_GITHUB_API_BASE", "http://127.0.0.1:1"),
    );
    let log = StageLogger::new("publish", Verbosity::Quiet);
    // No artifacts registered → fails downstream, but NOT on the gate.
    let err = publish_to_krew(&mut ctx, "mytool", &log)
        .expect_err("no artifacts → must still fail downstream");
    let msg = format!("{err:#}");
    assert!(
        !msg.contains("short_description is not set"),
        "short_description must fall back to Cargo.toml description, not gate-bail; got: {msg}"
    );
    assert!(
        !msg.contains("description is not set"),
        "description must resolve from Cargo.toml; got: {msg}"
    );
}

#[test]
fn krew_retain_on_rollback_defaults_to_false() {
    // No config override for `retain_on_rollback` ⇒ the built-in default is
    // false: a rolled-back krew publish closes its PR (does not retain it).
    let p = KrewPublisher::new();
    assert!(!p.retain_on_rollback());
}

#[test]
fn collect_krew_target_none_when_crate_absent_from_universe() {
    // A crate name that is not in the resolved universe cannot be snapshotted —
    // `find_crate_in_universe` returns None, so the collector short-circuits to
    // Ok(None) rather than fabricating a target for a non-existent crate.
    let ctx = TestContextBuilder::new().project_name("demo").build();
    let log = ctx.logger("publish");
    assert!(
        collect_krew_target(&ctx, "ghost", &log)
            .expect("no error")
            .is_none()
    );
}

#[test]
fn collect_krew_target_none_when_crate_has_no_krew_block() {
    // A crate present in the universe but carrying no `publish.krew` block has
    // nothing to roll back — Ok(None), no branch/target recorded.
    let plain = CrateConfig {
        name: "core".to_string(),
        path: ".".to_string(),
        ..Default::default()
    };
    let ctx = TestContextBuilder::new().crates(vec![plain]).build();
    let log = ctx.logger("publish");
    assert!(
        collect_krew_target(&ctx, "core", &log)
            .expect("no error")
            .is_none()
    );
}

#[test]
fn collect_krew_target_none_when_repository_has_no_owner_name() {
    // A krew block with no `repository` cannot resolve a fork owner, so no PR
    // branch can be pushed and no rollback target is recorded — Ok(None).
    let c = CrateConfig {
        name: "core".to_string(),
        path: ".".to_string(),
        publish: Some(PublishConfig {
            krew: Some(KrewConfig {
                repository: None,
                short_description: Some("a kubectl plugin".to_string()),
                description: Some("a kubectl plugin".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let ctx = TestContextBuilder::new().crates(vec![c]).build();
    let log = ctx.logger("publish");
    assert!(
        collect_krew_target(&ctx, "core", &log)
            .expect("no error")
            .is_none()
    );
}

#[test]
fn requirements_declare_git_and_krew_token_for_active_config() {
    // An active krew config (not skipped, repository set) must declare its
    // env/tool requirements: the `git` clone tool and the KREW_INDEX_TOKEN the
    // PR-direct flow authenticates with.
    let ctx = TestContextBuilder::new()
        .crates(vec![krew_crate("demo")])
        .build();
    let reqs = KrewPublisher::new().requirements(&ctx);
    assert!(
        !reqs.is_empty(),
        "an active krew config must declare requirements"
    );
    let dumped = format!("{reqs:?}");
    assert!(
        dumped.contains("KREW_INDEX_TOKEN"),
        "requirements must name the krew token env var; got {dumped}"
    );
    assert!(
        dumped.contains("git"),
        "the PR-direct flow clones, so `git` must be required; got {dumped}"
    );
}

// Rollback close-PR flow driven end-to-end over a loopback GitHub-API responder
//
// `KrewPublisher::rollback` calls the NON-`_with_env` github_pr wrappers, which
// read the API base from the PROCESS env, so these tests set
// `ANODIZER_GITHUB_API_BASE` under the crate `env_mutex` (paired restore). The
// rollback token is supplied through the Context's scoped env source
// (`KREW_INDEX_TOKEN`). Each test scripts the two GitHub endpoints the close
// flow hits: `GET .../pulls?state=open&head=...` then `PATCH .../pulls/{n}`.

/// Drive one recorded krew PR target's rollback against `routes` and return the
/// captured log. `routes` scripts the GitHub-API responder the close flow hits.
fn run_krew_rollback_over(
    routes: Vec<anodizer_core::test_helpers::scripted_responder::ScriptedRoute>,
    left: Option<&str>,
) -> (
    anodizer_core::log::LogCapture,
    std::sync::Arc<
        std::sync::Mutex<Vec<anodizer_core::test_helpers::scripted_responder::RequestLog>>,
    >,
) {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use anodizer_core::test_helpers::scripted_responder::spawn_scripted_responder;
    let (addr, req_log) = spawn_scripted_responder(routes);
    let capture = anodizer_core::log::LogCapture::new();
    let mut ctx = TestContextBuilder::new()
        .env("KREW_INDEX_TOKEN", "krew-tok")
        .env("ANODIZER_GITHUB_API_BASE", format!("http://{addr}"))
        .build();
    ctx.with_log_capture(capture.clone());
    let mut evidence = PublishEvidence::new("krew");
    evidence.extra =
        anodizer_core::PublishEvidenceExtra::Krew(anodizer_core::publish_evidence::KrewExtra {
            krew_targets: vec![KrewPrTarget {
                pr_url: None,
                target: "demo".into(),
                upstream_owner: "kubernetes-sigs".into(),
                upstream_repo: "krew-index".into(),
                fork_owner: "acme".into(),
                branch: "demo-v1.2.3".into(),
                token_env_var: Some("KREW_INDEX_TOKEN".into()),
            }],
        });

    let res = KrewPublisher::new().rollback(&mut ctx, &evidence);
    match left {
        None => res.expect("nothing is left in place, so the rollback succeeds"),
        Some(label) => {
            let err = format!("{:#}", res.expect_err("a PR left open fails the row"));
            assert!(
                err.starts_with(&format!("krew rollback left 1 target in place: {label}; ")),
                "{err}"
            );
        }
    }
    (capture, req_log)
}

use anodizer_core::test_helpers::scripted_responder::ScriptedRoute;

/// One open PR found + PATCH 200 ⇒ a fresh close: the summary reports one
/// closed PR, and both the query and the close request were actually issued.
#[test]
fn krew_rollback_closes_open_pr() {
    let (cap, req_log) = run_krew_rollback_over(
        vec![
            ScriptedRoute {
                method: "GET",
                path_pattern: "/repos/kubernetes-sigs/krew-index/pulls?state=open&head=acme:demo-v1.2.3&per_page=100",
                response: "HTTP/1.1 200 OK\r\nContent-Length: 14\r\n\r\n[{\"number\":7}]",
                times: None,
            },
            ScriptedRoute {
                method: "PATCH",
                path_pattern: "/repos/kubernetes-sigs/krew-index/pulls/7",
                response: "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}",
                times: None,
            },
        ],
        None,
    );
    let all = cap.all_messages();
    assert!(
        all.iter()
            .any(|(_, m)| m == "krew rollback closed 1 pull request, 0 pull requests already closed, 0 pull requests left in place by design, 0 failures"),
        "one open PR PATCHed 200 must tally as a single fresh close: {all:?}"
    );
    let reqs = req_log.lock().unwrap();
    assert!(
        reqs.iter()
            .any(|r| r.method == "PATCH" && r.path.ends_with("/pulls/7")),
        "the close must issue a PATCH against the found PR: {reqs:?}"
    );
}

/// No open PRs for the head ⇒ the PR is already closed: the rollback says so
/// at status, sends NO PATCH and converges.
#[test]
fn krew_rollback_with_no_open_pr_for_head_converges() {
    let (cap, req_log) = run_krew_rollback_over(
        vec![
            ScriptedRoute {
                method: "GET",
                path_pattern: "/repos/kubernetes-sigs/krew-index/pulls?state=open&head=acme:demo-v1.2.3&per_page=100",
                response: "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]",
                times: None,
            },
            ScriptedRoute {
                method: "GET",
                path_pattern: "/repos/kubernetes-sigs/krew-index/pulls?state=closed&head=acme:demo-v1.2.3&per_page=100",
                response: "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]",
                times: None,
            },
        ],
        None,
    );
    let all = cap.all_messages();
    assert!(
        all.iter().any(|(_, m)| m
            == "no open krew PR for head=acme:demo-v1.2.3 against kubernetes-sigs/krew-index; nothing to close"),
        "an empty PR list closes nothing: {all:?}"
    );
    assert_eq!(cap.warn_count(), 0, "{all:?}");
    let reqs = req_log.lock().unwrap();
    assert!(
        !reqs.iter().any(|r| r.method == "PATCH"),
        "no PATCH may be issued when no PR is open: {reqs:?}"
    );
}

/// A merged krew PR cannot be undone by a close: the row is left in place by
/// design, naming the merged PR, and no PATCH is sent.
#[test]
fn krew_rollback_of_a_merged_pr_leaves_it_in_place_by_design() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use anodizer_core::test_helpers::scripted_responder::spawn_scripted_responder;
    let (addr, req_log) = spawn_scripted_responder(vec![
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/kubernetes-sigs/krew-index/pulls?state=open&head=acme:demo-v1.2.3&per_page=100",
            response: "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]",
            times: None,
        },
        ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/kubernetes-sigs/krew-index/pulls?state=closed&head=acme:demo-v1.2.3&per_page=100",
            response: "HTTP/1.1 200 OK\r\nContent-Length: 115\r\n\r\n[{\"number\":8,\"html_url\":\"https://github.com/kubernetes-sigs/krew-index/pull/8\",\"merged_at\":\"2026-01-01T00:00:00Z\"}]",
            times: None,
        },
    ]);
    let capture = anodizer_core::log::LogCapture::new();
    let mut ctx = TestContextBuilder::new()
        .env("KREW_INDEX_TOKEN", "krew-tok")
        .env("ANODIZER_GITHUB_API_BASE", format!("http://{addr}"))
        .build();
    ctx.with_log_capture(capture.clone());
    let mut evidence = PublishEvidence::new("krew");
    evidence.extra =
        anodizer_core::PublishEvidenceExtra::Krew(anodizer_core::publish_evidence::KrewExtra {
            krew_targets: vec![KrewPrTarget {
                pr_url: None,
                target: "demo".into(),
                upstream_owner: "kubernetes-sigs".into(),
                upstream_repo: "krew-index".into(),
                fork_owner: "acme".into(),
                branch: "demo-v1.2.3".into(),
                token_env_var: Some("KREW_INDEX_TOKEN".into()),
            }],
        });
    let err = KrewPublisher::new()
        .rollback(&mut ctx, &evidence)
        .expect_err("a merged PR is left in place by design");
    let by_design = err
        .downcast_ref::<anodizer_core::LeftInPlaceByDesign>()
        .expect("the row is left in place by design");
    assert_eq!(
        by_design.targets,
        ["demo (https://github.com/kubernetes-sigs/krew-index/pull/8)"]
    );
    assert!(
        capture.warn_messages().iter().any(|m| m.contains(
            "krew PR https://github.com/kubernetes-sigs/krew-index/pull/8 for demo was merged"
        )),
        "{:?}",
        capture.warn_messages()
    );
    assert!(!req_log.lock().unwrap().iter().any(|r| r.method == "PATCH"));
}

/// A 403 on the PR query ⇒ the actionable auth-failure warn (not the
/// misleading "no PR found"), and no close is attempted.
#[test]
fn krew_rollback_warns_on_pr_query_auth_failure() {
    let (cap, req_log) = run_krew_rollback_over(
        vec![ScriptedRoute {
            method: "GET",
            path_pattern: "/repos/kubernetes-sigs/krew-index/pulls?state=open&head=acme:demo-v1.2.3&per_page=100",
            response: "HTTP/1.1 403 Forbidden\r\nContent-Length: 9\r\n\r\nforbidden",
            times: None,
        }],
        Some("demo"),
    );
    assert!(
        cap.warn_messages()
            .iter()
            .any(|m| m.contains("failed to query krew upstream kubernetes-sigs/krew-index")),
        "a 403 on the query must log the actionable failure warn: {:?}",
        cap.warn_messages()
    );
    let reqs = req_log.lock().unwrap();
    assert!(
        !reqs.iter().any(|r| r.method == "PATCH"),
        "a failed query must not proceed to a close: {reqs:?}"
    );
}

/// PATCH returns 410 ⇒ the desired end-state ("PR not open") is already true;
/// bucketed as already-closed (a success), not a failure.
#[test]
fn krew_rollback_treats_gone_pr_as_already_closed() {
    let (cap, _req_log) = run_krew_rollback_over(
        vec![
            ScriptedRoute {
                method: "GET",
                path_pattern: "/repos/kubernetes-sigs/krew-index/pulls?state=open&head=acme:demo-v1.2.3&per_page=100",
                response: "HTTP/1.1 200 OK\r\nContent-Length: 14\r\n\r\n[{\"number\":7}]",
                times: None,
            },
            ScriptedRoute {
                method: "PATCH",
                path_pattern: "/repos/kubernetes-sigs/krew-index/pulls/7",
                response: "HTTP/1.1 410 Gone\r\nContent-Length: 4\r\n\r\ngone",
                times: None,
            },
        ],
        None,
    );
    let all = cap.all_messages();
    assert!(
        all.iter()
            .any(|(_, m)| m == "krew rollback closed 0 pull requests, 1 pull request already closed, 0 pull requests left in place by design, 0 failures"),
        "a 410 PATCH must tally as already-closed, not failed: {all:?}"
    );
    assert!(
        all.iter()
            .any(|(_, m)| m.contains("already closed/deleted upstream")),
        "the already-closed status line must name the existing state: {all:?}"
    );
}

/// PATCH returns 500 ⇒ a genuine failure: bucketed as failed with a
/// per-failure warn naming the PR URL.
#[test]
fn krew_rollback_counts_failed_close_on_server_error() {
    let (cap, _req_log) = run_krew_rollback_over(
        vec![
            ScriptedRoute {
                method: "GET",
                path_pattern: "/repos/kubernetes-sigs/krew-index/pulls?state=open&head=acme:demo-v1.2.3&per_page=100",
                response: "HTTP/1.1 200 OK\r\nContent-Length: 14\r\n\r\n[{\"number\":7}]",
                times: None,
            },
            ScriptedRoute {
                method: "PATCH",
                path_pattern: "/repos/kubernetes-sigs/krew-index/pulls/7",
                response: "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 5\r\n\r\nboom!",
                times: None,
            },
        ],
        Some("https://github.com/kubernetes-sigs/krew-index/pull/7"),
    );
    let all = cap.all_messages();
    assert!(
        all.iter()
            .any(|(_, m)| m == "krew rollback closed 0 pull requests, 0 pull requests already closed, 0 pull requests left in place by design, 1 failure"),
        "a 500 PATCH must tally as a failure: {all:?}"
    );
    assert!(
        cap.warn_messages()
            .iter()
            .any(|m| m.contains("github.com/kubernetes-sigs/krew-index/pull/7")),
        "the failure warn must name the PR URL for manual cleanup: {:?}",
        cap.warn_messages()
    );
}

fn krew_crate_with(name: &str, repo: RepositoryConfig, plugin: Option<&str>) -> CrateConfig {
    CrateConfig {
        name: name.to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        publish: Some(PublishConfig {
            krew: Some(KrewConfig {
                repository: Some(repo),
                name: plugin.map(str::to_string),
                short_description: Some("a kubectl plugin".to_string()),
                description: Some("a kubectl plugin".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn krew_target(
    ctx: &anodizer_core::context::Context,
    crate_name: &str,
) -> Option<crate::util::PrReconcileTarget> {
    super::publisher::build_krew_reconcile_target(ctx, crate_name).expect("builder ok")
}

#[test]
fn build_krew_reconcile_target_defaults_to_the_canonical_krew_index() {
    let repo = RepositoryConfig {
        owner: Some("acme".to_string()),
        name: Some("krew-index-fork".to_string()),
        ..Default::default()
    };
    let ctx = TestContextBuilder::new()
        .crates(vec![krew_crate_with("x", repo, None)])
        .build();
    let t = krew_target(&ctx, "x").expect("target built");
    // The PR is opened against the canonical index, never the fork — probing the
    // fork would find no open PR and re-submit a duplicate.
    assert_eq!(t.upstream_owner, "kubernetes-sigs");
    assert_eq!(t.upstream_repo, "krew-index");
}

#[test]
fn build_krew_reconcile_target_honors_an_explicit_pull_request_base() {
    let repo = RepositoryConfig {
        owner: Some("acme".to_string()),
        name: Some("krew-index-fork".to_string()),
        pull_request: Some(anodizer_core::config::PullRequestConfig {
            enabled: Some(true),
            base: Some(anodizer_core::config::PullRequestBaseConfig {
                owner: Some("private-org".to_string()),
                name: Some("internal-index".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let ctx = TestContextBuilder::new()
        .crates(vec![krew_crate_with("x", repo, None)])
        .build();
    let t = krew_target(&ctx, "x").expect("target built");
    assert_eq!(t.upstream_owner, "private-org");
    assert_eq!(t.upstream_repo, "internal-index");
}

#[test]
fn build_krew_reconcile_target_title_is_sourced_from_the_submitter() {
    let repo = RepositoryConfig {
        owner: Some("acme".to_string()),
        name: Some("krew-index-fork".to_string()),
        ..Default::default()
    };
    let ctx = TestContextBuilder::new()
        .crates(vec![krew_crate_with("x", repo, None)])
        .build();
    let t = krew_target(&ctx, "x").expect("target built");
    // A probe that re-derives the title drifts silently from the submitter and
    // reports Complete for a PR that was never opened.
    assert_eq!(t.title, crate::krew::publish::pr_title("x", &t.version));
}

#[test]
fn build_krew_reconcile_target_renders_a_templated_plugin_name() {
    let repo = RepositoryConfig {
        owner: Some("acme".to_string()),
        name: Some("krew-index-fork".to_string()),
        ..Default::default()
    };
    let ctx = TestContextBuilder::new()
        .crates(vec![krew_crate_with(
            "x",
            repo,
            Some("{{ .ProjectName }}-plugin"),
        )])
        .build();
    let t = krew_target(&ctx, "x").expect("target built");
    assert!(!t.package.contains("{{"), "unrendered name: {}", t.package);
    assert!(t.package.ends_with("-plugin"), "got {}", t.package);
}

#[test]
fn build_krew_reconcile_target_without_a_krew_block_is_none() {
    let crate_cfg = CrateConfig {
        name: "x".to_string(),
        path: ".".to_string(),
        ..Default::default()
    };
    let ctx = TestContextBuilder::new().crates(vec![crate_cfg]).build();
    assert!(krew_target(&ctx, "x").is_none());
}

/// A crate whose `repository:` names no owner/name disqualifies itself only:
/// the crate after it in the same run still reaches its publish path.
#[test]
fn missing_repository_skips_the_entry_and_keeps_the_next_one() {
    let mut broken = krew_crate("alpha");
    broken
        .publish
        .as_mut()
        .unwrap()
        .krew
        .as_mut()
        .unwrap()
        .repository = None;
    let scope_repo = crate::testing::hermetic_tagged_repo();
    let mut ctx = TestContextBuilder::new()
        .crates(vec![broken, krew_crate("beta")])
        .dry_run(true)
        .project_root(scope_repo.path().to_path_buf())
        .build();
    let (_log, capture) = anodizer_core::log::StageLogger::with_capture(
        "publish",
        anodizer_core::log::Verbosity::Normal,
    );
    ctx.with_log_capture(capture.clone());

    KrewPublisher::new()
        .run(&mut ctx)
        .expect("a repository-less entry must not fail the publisher");
    assert!(
        ctx.pending_outcome.is_none(),
        "a dry run that would publish the next entry reads as landed, not skipped: {:?}",
        ctx.pending_outcome
    );

    let events = ctx.skip_memento.snapshot();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].stage, "krew");
    assert_eq!(events[0].label, "alpha");
    assert_eq!(events[0].reason, "repository.name is not set");
    let logged: String = capture
        .all_messages()
        .into_iter()
        .map(|(_, m)| m)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        logged.contains("would submit Krew plugin manifest for 'beta'"),
        "the entry after the skipped one must still run; got: {logged}"
    );
}

/// The rollback's no-token warning lists the sources [`rollback_pr_token`]
/// reads, in its order, on a GitHub run and on a GitLab run.
#[test]
fn the_rollback_no_token_warning_lists_the_sources_the_rollback_reads() {
    use anodizer_core::scm::ScmTokenType;
    let target = KrewPrTarget {
        pr_url: None,
        target: "demo".into(),
        upstream_owner: "kubernetes-sigs".into(),
        upstream_repo: "krew-index".into(),
        fork_owner: "acme".into(),
        branch: "demo-v1.2.3".into(),
        token_env_var: Some("KREW_INDEX_TOKEN".into()),
    };
    for token_type in [ScmTokenType::GitHub, ScmTokenType::GitLab] {
        let order =
            crate::util::hint_probe::read_order(token_type, &["KREW_INDEX_TOKEN"], &|ctx, repo| {
                let mut c = krew_crate("demo");
                if let Some(krew) = c.publish.as_mut().and_then(|p| p.krew.as_mut()) {
                    krew.repository = Some(repo);
                }
                ctx.config.crates = vec![c];
                rollback_pr_token(ctx, &target)
            });
        let mut ctx = TestContextBuilder::new().sealed_env().build();
        ctx.token_type = token_type;
        let warning = rollback_no_token_warning(&ctx, &target);
        let hint = warning
            .split_once("(the rollback read ")
            .and_then(|(_, rest)| rest.strip_suffix(')'))
            .unwrap_or_else(|| panic!("the warning states the order: {warning}"));
        crate::util::hint_probe::assert_hint_lists(
            "krew rollback",
            token_type,
            hint,
            &order,
            "krew",
        );
    }
}

#[test]
fn the_krew_index_is_searched_on_github_com_whatever_host_the_config_names_in_every_config_mode() {
    use crate::enterprise_host_tests::{ENV_API, enterprise_ctx};
    for mode in anodizer_core::test_helpers::tag_families::SCOPE_MODES {
        let (_repo, ctx) = enterprise_ctx(mode, |c| c.publish = krew_crate(&c.name).publish);
        let t = crate::krew::publisher::build_krew_reconcile_target(&ctx, "app")
            .expect("builder ok")
            .expect("target built");
        assert_eq!(
            t.api_base, ENV_API,
            "mode {mode}: the public index ignores github_urls"
        );
    }
}
