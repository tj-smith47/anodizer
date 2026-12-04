use super::*;
use anodizer_core::config::Config;
use anodizer_core::context::ContextOptions;
use anodizer_core::publish_evidence::{BlobExtra, CargoExtra, NpmExtra, PublishEvidence};
use anodizer_core::publish_report::{PublishReport, PublisherGroup, SkipReason};
use std::cell::Cell;

fn ctx_with_report(report: PublishReport) -> Context {
    let mut ctx = Context::new(Config::default(), ContextOptions::default());
    ctx.set_publish_report(report);
    ctx
}

fn result_with(
    name: &str,
    outcome: PublisherOutcome,
    extra: PublishEvidenceExtra,
) -> PublisherResult {
    let mut evidence = PublishEvidence::new(name);
    evidence.extra = extra;
    PublisherResult {
        name: name.to_string(),
        group: PublisherGroup::Submitter,
        required: true,
        outcome,
        evidence: Some(evidence),
        entry_skips: Vec::new(),
        entry_owners: Default::default(),
        crate_name: None,
    }
}

fn cargo_extra(targets: &[(&str, &str)]) -> PublishEvidenceExtra {
    PublishEvidenceExtra::Cargo(CargoExtra {
        cargo_yank_targets: targets
            .iter()
            .map(|(n, v)| CargoYankTargetSnapshot {
                name: n.to_string(),
                version: v.to_string(),
                registry: None,
                index: None,
            })
            .collect(),
    })
}

fn npm_extra(targets: &[(&str, &str)]) -> PublishEvidenceExtra {
    PublishEvidenceExtra::Npm(NpmExtra {
        npm_targets: targets
            .iter()
            .map(|(p, v)| NpmTargetSnapshot {
                target: p.to_string(),
                package: p.to_string(),
                version: v.to_string(),
                registry: "https://registry.npmjs.org".to_string(),
                dist_tag: "latest".to_string(),
                ..Default::default()
            })
            .collect(),
    })
}

fn blob_extra(keys: &[&str]) -> PublishEvidenceExtra {
    PublishEvidenceExtra::Blob(BlobExtra {
        blob_targets: keys
            .iter()
            .map(|k| BlobTargetSnapshot {
                provider: "s3".to_string(),
                bucket: "bkt".to_string(),
                key: k.to_string(),
                region: None,
                endpoint: None,
                endpoint_carries_secret: false,
                overwrote: false,
            })
            .collect(),
    })
}

/// A context whose loggers record every line, for asserting the
/// propagation status line.
fn ctx_capturing(report: PublishReport) -> (Context, anodizer_core::log::LogCapture) {
    let capture = anodizer_core::log::LogCapture::new();
    let mut ctx = ctx_with_report(report);
    ctx.with_log_capture(capture.clone());
    (ctx, capture)
}

/// The default-visible `status` lines a capture recorded, in order.
fn statuses(capture: &anodizer_core::log::LogCapture) -> Vec<String> {
    capture
        .all_messages()
        .into_iter()
        .filter(|(l, _)| *l == anodizer_core::log::LogLevel::Status)
        .map(|(_, m)| m)
        .collect()
}

/// A probe that answers each of `answers` in turn, then repeats the last.
/// `None` is an indeterminate probe failure.
fn scripted(answers: Vec<Option<bool>>) -> impl Fn() -> anyhow::Result<bool> {
    let calls = Cell::new(0usize);
    move || {
        let i = calls.get().min(answers.len() - 1);
        calls.set(calls.get() + 1);
        match answers[i] {
            Some(v) => Ok(v),
            None => anyhow::bail!("connection reset by peer"),
        }
    }
}

/// The retry policy every propagation test drives: several attempts, no
/// sleeping, so the orchestration is exercised in microseconds.
const FLAKY: PropagationRetry = PropagationRetry::immediate_attempts(5);

/// A registry that accepted a publish and has not served it yet is
/// propagating. The regression this closes: six of nine npm packages
/// answered 404 on the first probe and all nine were visible a minute
/// later, so a single-shot probe failed a release whose every artifact
/// was published.
#[test]
fn npm_probe_retries_until_the_registry_serves_the_version() {
    let report = PublishReport {
        results: vec![result_with(
            "npm",
            PublisherOutcome::Succeeded,
            npm_extra(&[("demo", "1.0.0")]),
        )],
        ..Default::default()
    };
    let (ctx, capture) = ctx_capturing(report);
    let log = test_logger(&ctx);
    let answers = scripted(vec![Some(false), Some(false), Some(true)]);
    let npm = |_: &str, _: &str, _: &str| answers();
    let probes = LandingProbes {
        propagation: FLAKY,
        npm_registry: &npm,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert!(issues.is_empty(), "{issues:?}");
    assert_eq!(
        capture.warn_count(),
        0,
        "a release whose packages all arrived must print no warning: {:?}",
        capture.warn_messages()
    );
    let lines = statuses(&capture);
    assert!(
        lines.iter().any(|m| m.starts_with(
            "npm: demo@1.0.0 visible on registry.npmjs.org (1/1 needed a propagation wait"
        )),
        "the result line carries the propagation count: {lines:?}"
    );
}

#[test]
fn npm_probe_reports_the_absence_once_the_window_closes() {
    let report = PublishReport {
        results: vec![result_with(
            "npm",
            PublisherOutcome::Succeeded,
            npm_extra(&[("demo", "1.0.0")]),
        )],
        ..Default::default()
    };
    let ctx = failing_on_not_visible(ctx_with_report(report));
    let log = test_logger(&ctx);
    let npm = |_: &str, _: &str, _: &str| Ok(false);
    let probes = LandingProbes {
        propagation: FLAKY,
        npm_registry: &npm,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert_eq!(issues.len(), 1);
    assert!(
        issues[0].contains("demo@1.0.0") && issues[0].contains("is not visible"),
        "the wording after the window closes is unchanged: {issues:?}"
    );
}

#[test]
fn npm_probe_error_then_success_is_not_an_issue() {
    let report = PublishReport {
        results: vec![result_with(
            "npm",
            PublisherOutcome::Succeeded,
            npm_extra(&[("demo", "1.0.0")]),
        )],
        ..Default::default()
    };
    let ctx = ctx_with_report(report);
    let log = test_logger(&ctx);
    let answers = scripted(vec![None, Some(true)]);
    let npm = |_: &str, _: &str, _: &str| answers();
    let probes = LandingProbes {
        propagation: FLAKY,
        npm_registry: &npm,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert!(issues.is_empty(), "{issues:?}");
}

#[test]
fn cargo_probe_retries_a_propagating_sparse_index() {
    let report = PublishReport {
        results: vec![result_with(
            "cargo",
            PublisherOutcome::Succeeded,
            cargo_extra(&[("app-core", "1.0.0")]),
        )],
        ..Default::default()
    };
    let ctx = ctx_with_report(report);
    let log = test_logger(&ctx);
    let answers = scripted(vec![Some(false), Some(false), Some(true)]);
    let cargo = |_: &str, _: &str| answers();
    let probes = LandingProbes {
        propagation: FLAKY,
        cargo_index: &cargo,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert!(issues.is_empty(), "{issues:?}");
}

#[test]
fn cargo_probe_reports_the_absence_once_the_window_closes() {
    let report = PublishReport {
        results: vec![result_with(
            "cargo",
            PublisherOutcome::Succeeded,
            cargo_extra(&[("app-core", "1.0.0")]),
        )],
        ..Default::default()
    };
    let ctx = failing_on_not_visible(ctx_with_report(report));
    let log = test_logger(&ctx);
    let cargo = |_: &str, _: &str| Ok(false);
    let probes = LandingProbes {
        propagation: FLAKY,
        cargo_index: &cargo,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert_eq!(issues.len(), 1);
    assert!(
        issues[0].contains("app-core@1.0.0") && issues[0].contains("not visible"),
        "{issues:?}"
    );
}

#[test]
fn cargo_probe_error_then_success_is_not_an_issue() {
    let report = PublishReport {
        results: vec![result_with(
            "cargo",
            PublisherOutcome::Succeeded,
            cargo_extra(&[("app-core", "1.0.0")]),
        )],
        ..Default::default()
    };
    let ctx = ctx_with_report(report);
    let log = test_logger(&ctx);
    let answers = scripted(vec![None, Some(true)]);
    let cargo = |_: &str, _: &str| answers();
    let probes = LandingProbes {
        propagation: FLAKY,
        cargo_index: &cargo,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert!(issues.is_empty(), "{issues:?}");
}

#[test]
fn blob_probe_retries_an_object_the_bucket_has_not_served_yet() {
    let report = PublishReport {
        results: vec![result_with(
            "blob",
            PublisherOutcome::Succeeded,
            blob_extra(&["dist/demo.tar.gz"]),
        )],
        ..Default::default()
    };
    let ctx = ctx_with_report(report);
    let log = test_logger(&ctx);
    let answers = scripted(vec![Some(false), Some(false), Some(true)]);
    let blob = |_: &BlobTargetSnapshot| answers();
    let probes = LandingProbes {
        propagation: FLAKY,
        blob_head: &blob,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert!(issues.is_empty(), "{issues:?}");
}

#[test]
fn blob_probe_reports_the_absence_once_the_window_closes() {
    let report = PublishReport {
        results: vec![result_with(
            "blob",
            PublisherOutcome::Succeeded,
            blob_extra(&["dist/demo.tar.gz"]),
        )],
        ..Default::default()
    };
    let ctx = failing_on_not_visible(ctx_with_report(report));
    let log = test_logger(&ctx);
    let blob = |_: &BlobTargetSnapshot| Ok(false);
    let probes = LandingProbes {
        propagation: FLAKY,
        blob_head: &blob,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert_eq!(issues.len(), 1);
    assert!(issues[0].contains("missing from the bucket"), "{issues:?}");
}

#[test]
fn blob_probe_error_then_success_is_not_an_issue() {
    let report = PublishReport {
        results: vec![result_with(
            "blob",
            PublisherOutcome::Succeeded,
            blob_extra(&["dist/demo.tar.gz"]),
        )],
        ..Default::default()
    };
    let ctx = ctx_with_report(report);
    let log = test_logger(&ctx);
    let answers = scripted(vec![None, Some(true)]);
    let blob = |_: &BlobTargetSnapshot| answers();
    let probes = LandingProbes {
        propagation: FLAKY,
        blob_head: &blob,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert!(issues.is_empty(), "{issues:?}");
}

#[test]
fn snapcraft_probe_retries_a_channel_map_that_has_not_caught_up() {
    let report = PublishReport {
        results: vec![result_with(
            "snapcraft",
            PublisherOutcome::Succeeded,
            snapcraft_extra(&[("demo", "1.2.3", Some("stable"), false)]),
        )],
        ..Default::default()
    };
    let ctx = ctx_with_report(report);
    let log = test_logger(&ctx);
    let answers = scripted(vec![Some(false), Some(false), Some(true)]);
    let snap = |_: &str, _: &str, _: Option<&str>| answers();
    let probes = LandingProbes {
        propagation: FLAKY,
        snap_channel_map: &snap,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert!(issues.is_empty(), "{issues:?}");
}

#[test]
fn snapcraft_probe_reports_the_absence_once_the_window_closes() {
    let report = PublishReport {
        results: vec![result_with(
            "snapcraft",
            PublisherOutcome::Succeeded,
            snapcraft_extra(&[("demo", "1.2.3", Some("stable"), false)]),
        )],
        ..Default::default()
    };
    let ctx = failing_on_not_visible(ctx_with_report(report));
    let log = test_logger(&ctx);
    let snap = |_: &str, _: &str, _: Option<&str>| Ok(false);
    let probes = LandingProbes {
        propagation: FLAKY,
        snap_channel_map: &snap,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert_eq!(issues.len(), 1);
    assert!(
        issues[0].contains("not in the store's channel map"),
        "{issues:?}"
    );
}

#[test]
fn snapcraft_probe_error_then_success_is_not_an_issue() {
    let report = PublishReport {
        results: vec![result_with(
            "snapcraft",
            PublisherOutcome::Succeeded,
            snapcraft_extra(&[("demo", "1.2.3", Some("stable"), false)]),
        )],
        ..Default::default()
    };
    let ctx = ctx_with_report(report);
    let log = test_logger(&ctx);
    let answers = scripted(vec![None, Some(true)]);
    let snap = |_: &str, _: &str, _: Option<&str>| answers();
    let probes = LandingProbes {
        propagation: FLAKY,
        snap_channel_map: &snap,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert!(issues.is_empty(), "{issues:?}");
}

/// Probes that must never fire — for paths that filter before probing.
fn panicking_probes() -> LandingProbes<'static> {
    LandingProbes {
        propagation: PropagationRetry::IMMEDIATE,
        cargo_index: &|n, v| panic!("cargo probe must not fire for {n}@{v}"),
        npm_registry: &|_, p, v| panic!("npm probe must not fire for {p}@{v}"),
        pypi_index: &|_, f| panic!("pypi probe must not fire for {f}"),
        blob_head: &|t| panic!("blob probe must not fire for {}", t.key),
        snap_channel_map: &|s, v, _| panic!("snap probe must not fire for {s} {v}"),
        docker_manifest: &|i| panic!("docker probe must not fire for {i}"),
    }
}

/// A context carrying image artifacts as the docker stage registered
/// them, with no publish report — docker files none.
fn ctx_with_pushed_images(
    images: &[(&str, Option<&str>, bool)],
) -> (Context, anodizer_core::log::LogCapture) {
    let capture = anodizer_core::log::LogCapture::new();
    let mut ctx = Context::new(Config::default(), ContextOptions::default());
    ctx.with_log_capture(capture.clone());
    for (reference, digest, pushed) in images {
        let mut metadata = std::collections::HashMap::new();
        metadata.insert("tag".to_string(), (*reference).to_string());
        if let Some(d) = digest {
            metadata.insert("digest".to_string(), (*d).to_string());
        }
        if *pushed {
            metadata.insert(
                anodizer_core::artifact::PUSHED_META.to_string(),
                anodizer_core::artifact::PUSHED_VALUE.to_string(),
            );
        }
        ctx.artifacts.add(anodizer_core::artifact::Artifact {
            kind: anodizer_core::artifact::ArtifactKind::DockerImageV2,
            name: (*reference).to_string(),
            path: std::path::PathBuf::from(*reference),
            target: None,
            crate_name: "app".to_string(),
            metadata,
            size: None,
        });
    }
    (ctx, capture)
}

fn test_logger(ctx: &Context) -> StageLogger {
    ctx.logger("verify-release")
}

/// The same context under `verify_release.not_visible: fail`, where a
/// required publisher's unconfirmed landing is an issue.
fn failing_on_not_visible(mut ctx: Context) -> Context {
    ctx.config.verify_release.not_visible = anodizer_core::config::NotVisibleConfig::Fail;
    ctx
}

/// The six probe kinds, in the order `LandingProbes` declares them.
const PROBE_KINDS: [&str; 6] = ["cargo", "npm", "pypi", "blob", "snapcraft", "docker"];

/// What one run over a single target of `publisher` filed.
struct Filed {
    issues: Vec<String>,
    warnings: Vec<String>,
    warn_lines: Vec<String>,
}

/// Run the landing checks over one published target of `publisher` whose
/// probe answers `visible` (`None`: the registry could not be asked).
fn file_one_target(publisher: &str, visible: Option<bool>, fail: bool, required: bool) -> Filed {
    let answer = move || -> anyhow::Result<bool> {
        visible.ok_or_else(|| anyhow::anyhow!("503 Service Unavailable"))
    };
    let (ctx, capture) = if publisher == "docker" {
        ctx_with_pushed_images(&[("ghcr.io/owner/app:1.0.0", None, true)])
    } else {
        let extra = match publisher {
            "cargo" => cargo_extra(&[("app", "1.0.0")]),
            "npm" => npm_extra(&[("app", "1.0.0")]),
            "pypi" => pypi_extra(&["app-1.0.0-py3-none-any.whl"]),
            "blob" => blob_extra(&["v1/app.tar.gz"]),
            "snapcraft" => snapcraft_extra(&[("app", "1.0.0", Some("stable"), false)]),
            other => panic!("no landing probe for {other}"),
        };
        let mut result = result_with(publisher, PublisherOutcome::Succeeded, extra);
        result.required = required;
        ctx_capturing(PublishReport {
            results: vec![result],
            ..Default::default()
        })
    };
    let ctx = if fail {
        failing_on_not_visible(ctx)
    } else {
        ctx
    };
    let probes = LandingProbes {
        propagation: PropagationRetry::IMMEDIATE,
        cargo_index: &|_, _| answer(),
        npm_registry: &|_, _, _| answer(),
        pypi_index: &|_, _| answer(),
        blob_head: &|_| answer(),
        snap_channel_map: &|_, _, _| answer(),
        docker_manifest: &|_| answer().map(|seen| seen.then(|| "sha256:aa".to_string())),
    };
    let mut issues = Vec::new();
    let mut warnings = Vec::new();
    run_landing_checks(
        &ctx,
        &test_logger(&ctx),
        &probes,
        &mut issues,
        &mut warnings,
    );
    Filed {
        issues,
        warnings,
        warn_lines: capture.warn_messages(),
    }
}

#[test]
fn an_unconfirmed_landing_of_a_succeeded_publisher_is_a_warning_by_default() {
    for publisher in PROBE_KINDS {
        for visible in [Some(false), None] {
            let filed = file_one_target(publisher, visible, false, true);
            let case = format!("{publisher}, probe answered {visible:?}");
            assert!(filed.issues.is_empty(), "{case}: {:?}", filed.issues);
            assert_eq!(filed.warnings.len(), 1, "{case}: {:?}", filed.warnings);
            let finding = &filed.warnings[0];
            assert!(finding.starts_with(&format!("{publisher}: ")), "{case}");
            let why = if publisher == "docker" && visible.is_none() {
                "unverifiable docker landing not gating the release".to_string()
            } else {
                not_visible_warns()
            };
            assert_eq!(
                filed.warn_lines,
                vec![format!("{why} — {finding}")],
                "{case}: one warning line carrying the finding"
            );
        }
    }
}

#[test]
fn not_visible_fail_makes_an_unconfirmed_landing_of_a_required_publisher_an_issue() {
    for publisher in PROBE_KINDS {
        for visible in [Some(false), None] {
            let filed = file_one_target(publisher, visible, true, true);
            let case = format!("{publisher}, probe answered {visible:?}");
            // A docker registry that could not be asked stays a warning: the
            // probe holds no credential helper's token.
            if publisher == "docker" && visible.is_none() {
                assert!(filed.issues.is_empty(), "{case}: {:?}", filed.issues);
                assert_eq!(filed.warnings.len(), 1, "{case}");
                continue;
            }
            assert_eq!(filed.issues.len(), 1, "{case}: {:?}", filed.issues);
            assert!(
                filed.issues[0].starts_with(&format!("{publisher}: ")),
                "{case}"
            );
            assert!(filed.warnings.is_empty(), "{case}: {:?}", filed.warnings);
            assert!(
                filed.warn_lines.is_empty(),
                "{case}: {:?}",
                filed.warn_lines
            );
        }
    }
}

#[test]
fn not_visible_fail_leaves_an_optional_publishers_unconfirmed_landing_a_warning() {
    // Docker files no report row, so it has no `required` flag to turn off.
    for publisher in PROBE_KINDS.into_iter().filter(|p| *p != "docker") {
        for visible in [Some(false), None] {
            for fail in [true, false] {
                let filed = file_one_target(publisher, visible, fail, false);
                let case = format!("{publisher}, probe answered {visible:?}, fail {fail}");
                assert!(filed.issues.is_empty(), "{case}: {:?}", filed.issues);
                assert_eq!(filed.warnings.len(), 1, "{case}");
                assert_eq!(
                    filed.warn_lines,
                    vec![format!(
                        "optional publisher not gating the release (required: false) — {}",
                        filed.warnings[0]
                    )],
                    "{case}"
                );
            }
        }
    }
}

#[test]
fn the_npm_warning_keeps_the_staging_hint() {
    let filed = file_one_target("npm", Some(false), false, true);
    assert_eq!(
        filed.warn_lines,
        vec![
            "not failing the release (verify_release.not_visible: warn) — npm: app@1.0.0 \
             reported published but is not visible on registry.npmjs.org (npm may still be \
             staging it; a re-run converges once `npm view app@1.0.0` shows it)"
                .to_string()
        ]
    );
}

#[test]
fn the_landing_warning_quoted_in_the_verify_release_docs_is_what_the_check_prints() {
    let page =
        anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/verify-release.md");
    let quoted: Vec<&str> = page
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("Warning "))
        .collect();
    // The first is the asset warning, held by
    // `the_findings_quoted_in_the_verify_release_docs_are_what_the_gate_produces`.
    assert_eq!(quoted.len(), 3, "the warnings the page quotes");

    let (ctx, capture) = ctx_capturing(PublishReport {
        results: vec![result_with(
            "npm",
            PublisherOutcome::Succeeded,
            npm_extra(&[("myapp", "1.0.0")]),
        )],
        ..Default::default()
    });
    let probes = LandingProbes {
        propagation: PropagationRetry::IMMEDIATE,
        npm_registry: &|_, _, _| Ok(false),
        ..panicking_probes()
    };
    let mut warnings = Vec::new();
    run_landing_checks(
        &ctx,
        &test_logger(&ctx),
        &probes,
        &mut Vec::new(),
        &mut warnings,
    );
    let npm_warning = capture.warn_messages();
    assert_eq!(npm_warning.len(), 1, "{npm_warning:?}");

    let status_lines = |opening: &str| -> Vec<&str> {
        page.lines()
            .filter_map(|line| line.trim_start().strip_prefix("• "))
            .filter(|line| line.starts_with(opening))
            .collect()
    };
    assert_eq!(
        status_lines("post-publish checks passed"),
        vec![crate::passed_line(warnings.len())]
    );
    // The result line of the same run, printed above its warning.
    let result: Vec<String> = statuses(&capture)
        .into_iter()
        .filter(|m| m.starts_with("npm: "))
        .collect();
    assert_eq!(status_lines("npm: 0/1 "), result);

    // The page's docker warning: a registry that refuses the probe's
    // credential for the page's image.
    let (ctx, capture) = ctx_with_pushed_images(&[("ghcr.io/owner/myapp:1.0.0", None, true)]);
    let probes = LandingProbes {
        docker_manifest: &|_| anyhow::bail!("registry returned 401 Unauthorized"),
        ..panicking_probes()
    };
    run_landing_checks(
        &ctx,
        &test_logger(&ctx),
        &probes,
        &mut Vec::new(),
        &mut Vec::new(),
    );
    let produced: Vec<String> = npm_warning
        .into_iter()
        .chain(capture.warn_messages())
        .collect();
    assert_eq!(quoted[1..], produced);
}

#[test]
fn a_failed_required_publisher_and_a_digest_mismatch_fail_the_gate_under_either_setting() {
    for fail in [false, true] {
        let setting = |ctx: Context| {
            if fail {
                failing_on_not_visible(ctx)
            } else {
                ctx
            }
        };

        let ctx = setting(ctx_with_report(PublishReport {
            results: vec![result_with(
                "cargo",
                PublisherOutcome::Failed("registry 500".into()),
                cargo_extra(&[("app", "1.0.0")]),
            )],
            ..Default::default()
        }));
        let (mut issues, mut warnings) = (Vec::new(), Vec::new());
        run_landing_checks(
            &ctx,
            &test_logger(&ctx),
            &panicking_probes(),
            &mut issues,
            &mut warnings,
        );
        assert_eq!(
            issues,
            vec!["cargo: publish attempt failed this run — registry 500".to_string()],
            "fail {fail}"
        );
        assert!(warnings.is_empty(), "fail {fail}: {warnings:?}");

        let (ctx, _capture) =
            ctx_with_pushed_images(&[("ghcr.io/owner/app:1.0.0", Some("sha256:aa"), true)]);
        let ctx = setting(ctx);
        let probes = LandingProbes {
            propagation: PropagationRetry::IMMEDIATE,
            docker_manifest: &|_| Ok(Some("sha256:bb".to_string())),
            ..panicking_probes()
        };
        let (mut issues, mut warnings) = (Vec::new(), Vec::new());
        run_landing_checks(
            &ctx,
            &test_logger(&ctx),
            &probes,
            &mut issues,
            &mut warnings,
        );
        assert_eq!(
            issues,
            vec![
                "docker: ghcr.io/owner/app:1.0.0 was pushed as sha256:aa but ghcr.io serves \
                 sha256:bb"
                    .to_string()
            ],
            "fail {fail}"
        );
        assert!(warnings.is_empty(), "fail {fail}: {warnings:?}");
    }
}

#[test]
fn no_publish_report_probes_nothing() {
    let ctx = Context::new(Config::default(), ContextOptions::default());
    let log = test_logger(&ctx);
    let mut issues = Vec::new();
    let probed = run_landing_checks(
        &ctx,
        &log,
        &panicking_probes(),
        &mut issues,
        &mut Vec::new(),
    );
    assert_eq!(probed, 0);
    assert!(issues.is_empty());
}

#[test]
fn skipped_and_rolled_back_publishers_are_never_probed_or_flagged() {
    // Genuine skips / an intentionally-reverted publish published nothing
    // this run — no probe, no issue.
    let report = PublishReport {
        results: vec![
            result_with(
                "npm",
                PublisherOutcome::Skipped(SkipReason::Deselected),
                npm_extra(&[("app", "1.0.0")]),
            ),
            result_with("blob", PublisherOutcome::RolledBack, blob_extra(&["k"])),
        ],
        ..Default::default()
    };
    let ctx = ctx_with_report(report);
    let log = test_logger(&ctx);
    let mut issues = Vec::new();
    let probed = run_landing_checks(
        &ctx,
        &log,
        &panicking_probes(),
        &mut issues,
        &mut Vec::new(),
    );
    assert_eq!(probed, 0);
    assert!(issues.is_empty());
}

#[test]
fn attempted_and_failed_publisher_is_reported_as_a_landing_issue() {
    // A publisher the run actually tried to ship and failed is a landing
    // defect on its own — no probe needed, and it must not be silently
    // swallowed like a genuine skip.
    let report = PublishReport {
        results: vec![result_with(
            "cargo",
            PublisherOutcome::Failed("boom".into()),
            cargo_extra(&[("app", "1.0.0")]),
        )],
        ..Default::default()
    };
    let ctx = ctx_with_report(report);
    let log = test_logger(&ctx);
    let mut issues = Vec::new();
    let probed = run_landing_checks(
        &ctx,
        &log,
        &panicking_probes(),
        &mut issues,
        &mut Vec::new(),
    );
    assert_eq!(probed, 0);
    assert_eq!(issues.len(), 1);
    assert!(issues[0].contains("cargo"));
    assert!(issues[0].contains("boom"));
}

#[test]
fn failed_snapcraft_publish_is_reported_as_a_landing_issue() {
    let report = PublishReport {
        results: vec![result_with(
            "snapcraft",
            PublisherOutcome::Failed("store rejected upload: dedup collision".into()),
            snapcraft_extra(&[("app", "1.0.0", Some("stable"), false)]),
        )],
        ..Default::default()
    };
    let ctx = ctx_with_report(report);
    let log = test_logger(&ctx);
    let mut issues = Vec::new();
    let probed = run_landing_checks(
        &ctx,
        &log,
        &panicking_probes(),
        &mut issues,
        &mut Vec::new(),
    );
    assert_eq!(probed, 0);
    assert_eq!(issues.len(), 1);
    assert!(issues[0].contains("snapcraft"));
    assert!(issues[0].contains("dedup collision"));
}

/// Flip a result to advisory (`required: false`).
fn optional(mut result: PublisherResult) -> PublisherResult {
    result.required = false;
    result
}

#[test]
fn optional_publisher_failure_warns_but_never_fails_the_gate() {
    // The v0.21.0 regression: snapcraft is advisory (required: false) and
    // failed a Snap Store content-dedup. verify-release must NOT turn that
    // into a gate-failing issue — a fatal verdict here skips the downstream
    // OIDC leg and strands the REQUIRED registries (crates.io / npm / PyPI).
    let report = PublishReport {
        results: vec![optional(result_with(
            "snapcraft",
            PublisherOutcome::Failed(
                "store rejected upload: content-identical dedup at another version".into(),
            ),
            snapcraft_extra(&[("app", "1.0.0", Some("stable"), false)]),
        ))],
        ..Default::default()
    };
    let ctx = ctx_with_report(report);
    let log = test_logger(&ctx);
    let mut issues = Vec::new();
    let probed = run_landing_checks(
        &ctx,
        &log,
        &panicking_probes(),
        &mut issues,
        &mut Vec::new(),
    );
    assert_eq!(probed, 0);
    assert!(
        issues.is_empty(),
        "an optional publisher's failure must never fail the gate: {issues:?}"
    );
}

#[test]
fn required_publisher_failure_still_fails_the_gate() {
    // The `required` knob is the single source of truth: a required
    // publisher's failure stays fatal even after optional ones are relaxed.
    let report = PublishReport {
        results: vec![result_with(
            "cargo",
            PublisherOutcome::Failed("registry 500".into()),
            cargo_extra(&[("app", "1.0.0")]),
        )],
        ..Default::default()
    };
    let ctx = ctx_with_report(report);
    let log = test_logger(&ctx);
    let mut issues = Vec::new();
    run_landing_checks(
        &ctx,
        &log,
        &panicking_probes(),
        &mut issues,
        &mut Vec::new(),
    );
    assert_eq!(issues.len(), 1, "required failure must remain fatal");
    assert!(issues[0].contains("cargo"));
}

#[test]
fn optional_publisher_unverifiable_landing_warns_but_never_fails_the_gate() {
    // A required: false publisher that reported success but whose landing
    // cannot be confirmed (probe says absent) is a false-success — still
    // reported (warned) but never gate-failing, since the operator marked
    // it advisory. Required publishers keep failing on the same condition.
    let report = PublishReport {
        results: vec![optional(result_with(
            "snapcraft",
            PublisherOutcome::Succeeded,
            snapcraft_extra(&[("app", "1.0.0", Some("stable"), false)]),
        ))],
        ..Default::default()
    };
    let ctx = ctx_with_report(report);
    let log = test_logger(&ctx);
    let probes = LandingProbes {
        propagation: PropagationRetry::IMMEDIATE,
        cargo_index: &|n, v| panic!("cargo probe must not fire for {n}@{v}"),
        npm_registry: &|_, p, v| panic!("npm probe must not fire for {p}@{v}"),
        pypi_index: &|_, f| panic!("pypi probe must not fire for {f}"),
        blob_head: &|t| panic!("blob probe must not fire for {}", t.key),
        snap_channel_map: &|_, _, _| Ok(false),
        docker_manifest: &|i| panic!("docker probe must not fire for {i}"),
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert!(
        issues.is_empty(),
        "an optional publisher's unverifiable landing must not fail the gate: {issues:?}"
    );
}

#[test]
fn attempted_and_failed_homebrew_publisher_is_reported_as_a_landing_issue() {
    // homebrew has no independently-probeable landing target (no cargo
    // index / npm registry / bucket / Snap Store equivalent), but a
    // publisher this run actually attempted and failed is a landing
    // defect on its own merits regardless of whether it's one of the
    // six network-probed publishers — the name-list must not gate
    // whether a failure gets reported.
    let report = PublishReport {
        results: vec![result_with(
            "homebrew",
            PublisherOutcome::Failed("tap push rejected: formula conflict".into()),
            PublishEvidenceExtra::Empty,
        )],
        ..Default::default()
    };
    let ctx = ctx_with_report(report);
    let log = test_logger(&ctx);
    let mut issues = Vec::new();
    let probed = run_landing_checks(
        &ctx,
        &log,
        &panicking_probes(),
        &mut issues,
        &mut Vec::new(),
    );
    assert_eq!(
        probed, 0,
        "homebrew has no landing probe, only the issue report"
    );
    assert_eq!(issues.len(), 1);
    assert!(issues[0].contains("homebrew"));
    assert!(issues[0].contains("formula conflict"));
}

#[test]
fn config_skipped_snapcraft_is_not_a_landing_issue() {
    let report = PublishReport {
        results: vec![result_with(
            "snapcraft",
            PublisherOutcome::Skipped(SkipReason::NotConfigured),
            snapcraft_extra(&[]),
        )],
        ..Default::default()
    };
    let ctx = ctx_with_report(report);
    let log = test_logger(&ctx);
    let mut issues = Vec::new();
    let probed = run_landing_checks(
        &ctx,
        &log,
        &panicking_probes(),
        &mut issues,
        &mut Vec::new(),
    );
    assert_eq!(probed, 0);
    assert!(issues.is_empty());
}

#[test]
fn cargo_visible_versions_produce_no_issues() {
    let report = PublishReport {
        results: vec![result_with(
            "cargo",
            PublisherOutcome::Succeeded,
            cargo_extra(&[("app", "1.0.0"), ("app-core", "1.0.0")]),
        )],
        ..Default::default()
    };
    let ctx = ctx_with_report(report);
    let log = test_logger(&ctx);
    let calls = Cell::new(0usize);
    let cargo = |_: &str, _: &str| -> anyhow::Result<bool> {
        calls.set(calls.get() + 1);
        Ok(true)
    };
    let probes = LandingProbes {
        cargo_index: &cargo,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    let probed = run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert_eq!(probed, 1, "one publisher probed");
    assert_eq!(calls.get(), 2, "every published crate probed");
    assert!(issues.is_empty(), "{issues:?}");
}

#[test]
fn cargo_missing_version_is_an_issue_naming_the_crate() {
    let report = PublishReport {
        results: vec![result_with(
            "cargo",
            PublisherOutcome::Succeeded,
            cargo_extra(&[("app", "1.0.0"), ("app-core", "1.0.0")]),
        )],
        ..Default::default()
    };
    let ctx = failing_on_not_visible(ctx_with_report(report));
    let log = test_logger(&ctx);
    let cargo = |name: &str, _: &str| -> anyhow::Result<bool> { Ok(name != "app-core") };
    let probes = LandingProbes {
        cargo_index: &cargo,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert_eq!(issues.len(), 1);
    assert!(
        issues[0].contains("app-core@1.0.0") && issues[0].contains("not visible"),
        "{issues:?}"
    );
}

#[test]
fn cargo_probe_error_is_an_issue_not_a_silent_pass() {
    let report = PublishReport {
        results: vec![result_with(
            "cargo",
            PublisherOutcome::Succeeded,
            cargo_extra(&[("app", "1.0.0")]),
        )],
        ..Default::default()
    };
    let ctx = failing_on_not_visible(ctx_with_report(report));
    let log = test_logger(&ctx);
    let cargo = |_: &str, _: &str| -> anyhow::Result<bool> { anyhow::bail!("index unreachable") };
    let probes = LandingProbes {
        cargo_index: &cargo,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert_eq!(issues.len(), 1);
    assert!(
        issues[0].contains("could not probe") && issues[0].contains("index unreachable"),
        "{issues:?}"
    );
}

#[test]
fn cargo_custom_registry_targets_are_skipped_not_probed() {
    let extra = PublishEvidenceExtra::Cargo(CargoExtra {
        cargo_yank_targets: vec![CargoYankTargetSnapshot {
            name: "app".to_string(),
            version: "1.0.0".to_string(),
            registry: Some("my-registry".to_string()),
            index: None,
        }],
    });
    let report = PublishReport {
        results: vec![result_with("cargo", PublisherOutcome::Succeeded, extra)],
        ..Default::default()
    };
    let ctx = ctx_with_report(report);
    let log = test_logger(&ctx);
    let mut issues = Vec::new();
    // Panicking cargo probe proves the custom-registry target never
    // reaches the crates.io index probe.
    let probed = run_landing_checks(
        &ctx,
        &log,
        &panicking_probes(),
        &mut issues,
        &mut Vec::new(),
    );
    assert_eq!(probed, 0, "no crates.io-scoped target => nothing probed");
    assert!(issues.is_empty());
}

#[test]
fn npm_invisible_version_is_an_issue() {
    let report = PublishReport {
        results: vec![result_with(
            "npm",
            PublisherOutcome::Succeeded,
            npm_extra(&[("@scope/app", "1.0.0")]),
        )],
        ..Default::default()
    };
    let ctx = failing_on_not_visible(ctx_with_report(report));
    let log = test_logger(&ctx);
    let npm = |_: &str, _: &str, _: &str| Ok(false);
    let probes = LandingProbes {
        npm_registry: &npm,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    let probed = run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert_eq!(probed, 1);
    assert_eq!(issues.len(), 1);
    assert!(
        issues[0].contains("@scope/app@1.0.0")
            && issues[0].contains("registry.npmjs.org")
            && issues[0].contains("is not visible"),
        "a definitive 404 must read as 'not visible': {issues:?}"
    );
}

#[test]
fn npm_indeterminate_probe_is_a_distinct_issue_not_not_visible() {
    // A registry that could not be consulted (5xx/transport) must fail
    // closed as "could not confirm", never as "not visible" — an npm
    // version is immutable, so the latter would fail an already published
    // release on a transient outage.
    let report = PublishReport {
        results: vec![result_with(
            "npm",
            PublisherOutcome::Succeeded,
            npm_extra(&[("app", "3.0.0")]),
        )],
        ..Default::default()
    };
    let ctx = failing_on_not_visible(ctx_with_report(report));
    let log = test_logger(&ctx);
    let npm = |_: &str, _: &str, _: &str| Err(anyhow::anyhow!("502 Bad Gateway: registry down"));
    let probes = LandingProbes {
        npm_registry: &npm,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    let probed = run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert_eq!(probed, 1);
    assert_eq!(issues.len(), 1);
    assert!(
        issues[0].contains("could not confirm app@3.0.0") && !issues[0].contains("is not visible"),
        "indeterminate must be its own issue, not a false 'not visible': {issues:?}"
    );
}

#[test]
fn npm_visible_version_passes_with_recorded_coordinates() {
    let report = PublishReport {
        results: vec![result_with(
            "npm",
            PublisherOutcome::Succeeded,
            npm_extra(&[("app", "2.0.0")]),
        )],
        ..Default::default()
    };
    let ctx = ctx_with_report(report);
    let log = test_logger(&ctx);
    let seen = Cell::new(false);
    let npm = |registry: &str, package: &str, version: &str| {
        assert_eq!(registry, "https://registry.npmjs.org");
        assert_eq!(package, "app");
        assert_eq!(version, "2.0.0");
        seen.set(true);
        Ok(true)
    };
    let probes = LandingProbes {
        npm_registry: &npm,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert!(seen.get(), "probe must receive the recorded coordinates");
    assert!(issues.is_empty(), "{issues:?}");
}

#[test]
fn blob_missing_and_unverifiable_objects_are_distinct_issues() {
    let report = PublishReport {
        results: vec![result_with(
            "blob",
            PublisherOutcome::Succeeded,
            blob_extra(&["v1/app.tar.gz", "v1/checksums.txt", "v1/app.sig"]),
        )],
        ..Default::default()
    };
    let ctx = failing_on_not_visible(ctx_with_report(report));
    let log = test_logger(&ctx);
    let blob = |t: &BlobTargetSnapshot| -> anyhow::Result<bool> {
        match t.key.as_str() {
            "v1/app.tar.gz" => Ok(true),
            "v1/checksums.txt" => Ok(false),
            _ => anyhow::bail!("HEAD timed out"),
        }
    };
    let probes = LandingProbes {
        blob_head: &blob,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    let probed = run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert_eq!(probed, 1);
    assert_eq!(issues.len(), 2);
    assert!(
        issues
            .iter()
            .any(|i| i.contains("s3://bkt/v1/checksums.txt") && i.contains("missing")),
        "{issues:?}"
    );
    assert!(
        issues
            .iter()
            .any(|i| i.contains("s3://bkt/v1/app.sig") && i.contains("could not verify")),
        "{issues:?}"
    );
}

fn snapcraft_extra(targets: &[(&str, &str, Option<&str>, bool)]) -> PublishEvidenceExtra {
    PublishEvidenceExtra::Snapcraft(anodizer_core::publish_evidence::SnapcraftExtra {
        snapcraft_targets: targets
            .iter()
            .map(|(name, version, channel, held)| SnapcraftTargetSnapshot {
                crate_name: name.to_string(),
                package_name: name.to_string(),
                channel: channel.map(|c| c.to_string()),
                arch: None,
                revision: None,
                version: Some(version.to_string()),
                held_for_review: *held,
            })
            .collect(),
    })
}

#[test]
fn snapcraft_visible_version_passes_with_recorded_coordinates() {
    let report = PublishReport {
        results: vec![result_with(
            "snapcraft",
            PublisherOutcome::Succeeded,
            snapcraft_extra(&[("demo", "1.2.3", Some("stable"), false)]),
        )],
        ..Default::default()
    };
    let ctx = ctx_with_report(report);
    let log = test_logger(&ctx);
    let seen = Cell::new(false);
    let snap = |name: &str, version: &str, channel: Option<&str>| {
        assert_eq!(name, "demo");
        assert_eq!(version, "1.2.3");
        assert_eq!(channel, Some("stable"));
        seen.set(true);
        Ok(true)
    };
    let probes = LandingProbes {
        snap_channel_map: &snap,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    let probed = run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert_eq!(probed, 1);
    assert!(seen.get(), "probe must receive the recorded coordinates");
    assert!(issues.is_empty(), "{issues:?}");
}

#[test]
fn snapcraft_held_and_absent_version_reports_the_review_hold() {
    let report = PublishReport {
        results: vec![result_with(
            "snapcraft",
            PublisherOutcome::Succeeded,
            snapcraft_extra(&[("demo", "1.2.3", Some("stable"), true)]),
        )],
        ..Default::default()
    };
    let ctx = failing_on_not_visible(ctx_with_report(report));
    let log = test_logger(&ctx);
    let snap = |_: &str, _: &str, _: Option<&str>| Ok(false);
    let probes = LandingProbes {
        snap_channel_map: &snap,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert_eq!(issues.len(), 1);
    assert!(
        issues[0].contains("demo 1.2.3")
            && issues[0].contains("HELD for Snap Store manual review")
            && issues[0].contains("dashboard.snapcraft.io/snaps/demo/"),
        "a held-and-absent snap must name the review hold: {issues:?}"
    );
}

#[test]
fn snapcraft_absent_version_without_hold_reads_as_not_in_channel_map() {
    let report = PublishReport {
        results: vec![result_with(
            "snapcraft",
            PublisherOutcome::Succeeded,
            snapcraft_extra(&[("demo", "2.0.0", Some("stable"), false)]),
        )],
        ..Default::default()
    };
    let ctx = failing_on_not_visible(ctx_with_report(report));
    let log = test_logger(&ctx);
    let snap = |_: &str, _: &str, _: Option<&str>| Ok(false);
    let probes = LandingProbes {
        snap_channel_map: &snap,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert_eq!(issues.len(), 1);
    assert!(
        issues[0].contains("not in the store's channel map for channel 'stable'")
            && !issues[0].contains("HELD"),
        "{issues:?}"
    );
}

#[test]
fn snapcraft_probe_error_is_an_issue_not_a_silent_pass() {
    let report = PublishReport {
        results: vec![result_with(
            "snapcraft",
            PublisherOutcome::Succeeded,
            snapcraft_extra(&[("demo", "1.0.0", None, false)]),
        )],
        ..Default::default()
    };
    let ctx = failing_on_not_visible(ctx_with_report(report));
    let log = test_logger(&ctx);
    let snap = |_: &str, _: &str, _: Option<&str>| anyhow::bail!("store unreachable");
    let probes = LandingProbes {
        snap_channel_map: &snap,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert_eq!(issues.len(), 1);
    assert!(
        issues[0].contains("could not probe") && issues[0].contains("store unreachable"),
        "{issues:?}"
    );
}

#[test]
fn snapcraft_versionless_snapshot_is_skipped_not_probed() {
    // A pre-`version` snapshot has nothing honest to probe — the
    // panicking probe proves it is never consulted.
    let extra = PublishEvidenceExtra::Snapcraft(anodizer_core::publish_evidence::SnapcraftExtra {
        snapcraft_targets: vec![SnapcraftTargetSnapshot {
            crate_name: "demo".to_string(),
            package_name: "demo".to_string(),
            channel: Some("stable".to_string()),
            arch: None,
            revision: None,
            version: None,
            held_for_review: false,
        }],
    });
    let report = PublishReport {
        results: vec![result_with("snapcraft", PublisherOutcome::Succeeded, extra)],
        ..Default::default()
    };
    let ctx = ctx_with_report(report);
    let log = test_logger(&ctx);
    let mut issues = Vec::new();
    let probed = run_landing_checks(
        &ctx,
        &log,
        &panicking_probes(),
        &mut issues,
        &mut Vec::new(),
    );
    assert_eq!(probed, 0, "no version recorded => nothing probed");
    assert!(issues.is_empty());
}

#[test]
fn unrelated_succeeded_publishers_are_ignored() {
    let report = PublishReport {
        results: vec![result_with(
            "homebrew",
            PublisherOutcome::Succeeded,
            PublishEvidenceExtra::Empty,
        )],
        ..Default::default()
    };
    let ctx = ctx_with_report(report);
    let log = test_logger(&ctx);
    let mut issues = Vec::new();
    let probed = run_landing_checks(
        &ctx,
        &log,
        &panicking_probes(),
        &mut issues,
        &mut Vec::new(),
    );
    assert_eq!(probed, 0);
    assert!(issues.is_empty());
}

/// The attempt count never ends the default ladder before its window
/// closes, even when every sleep draws the shortest jitter.
#[test]
fn the_default_ladder_outlasts_its_window_at_the_shortest_jitter() {
    let retry = PropagationRetry::DEFAULT;
    let shortest: std::time::Duration = (2..=retry.policy.max_attempts)
        .map(|attempt| retry.policy.delay_for(attempt).mul_f64(0.8))
        .sum();
    assert!(
        shortest >= retry.budget,
        "{shortest:?} of backoff at -20% jitter against a {:?} window",
        retry.budget
    );
}

#[test]
fn the_propagation_window_never_outlives_the_run_deadline() {
    use std::time::{Duration, Instant};
    let retry = PropagationRetry::DEFAULT;

    let anchored = Instant::now();
    let open = retry.starting_now(None).sweep_deadline.expect("anchored");
    assert!(open >= anchored + Duration::from_secs(719), "{open:?}");
    assert!(
        open <= Instant::now() + Duration::from_secs(720),
        "{open:?}"
    );

    let far = Instant::now() + Duration::from_secs(3600);
    let capped = retry
        .starting_now(Some(far))
        .sweep_deadline
        .expect("anchored");
    assert!(
        capped < far,
        "the run deadline is far, so the window governs"
    );

    let near = Instant::now() + Duration::from_secs(10);
    assert_eq!(
        retry.starting_now(Some(near)).sweep_deadline,
        Some(near),
        "a run deadline inside the window governs instead"
    );

    let passed = Instant::now() - Duration::from_secs(1);
    assert_eq!(
        retry.starting_now(Some(passed)).sweep_deadline,
        Some(passed),
        "an already-spent run budget leaves no window at all"
    );
}

/// The window belongs to the sweep, not to one target: probing many
/// never-landing targets must cost ONE window, not one per target.
#[test]
fn a_sweep_over_many_targets_closes_within_one_window() {
    use std::time::{Duration, Instant};
    let packages: Vec<(&str, &str)> = vec![
        ("a", "1.0.0"),
        ("b", "1.0.0"),
        ("c", "1.0.0"),
        ("d", "1.0.0"),
        ("e", "1.0.0"),
        ("f", "1.0.0"),
    ];
    let report = PublishReport {
        results: vec![result_with(
            "npm",
            PublisherOutcome::Succeeded,
            npm_extra(&packages),
        )],
        ..Default::default()
    };
    let ctx = failing_on_not_visible(ctx_with_report(report));
    let log = test_logger(&ctx);
    let window = Duration::from_millis(120);
    let propagation = PropagationRetry {
        policy: anodizer_core::retry::RetryPolicy {
            max_attempts: 100,
            base_delay: Duration::from_millis(20),
            max_delay: Duration::from_millis(20),
        },
        budget: window,
        ..PropagationRetry::DEFAULT
    }
    .starting_now(None);
    let npm = |_: &str, _: &str, _: &str| Ok(false);
    let probes = LandingProbes {
        propagation,
        npm_registry: &npm,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    let started = Instant::now();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    let spent = started.elapsed();
    assert_eq!(issues.len(), packages.len(), "{issues:?}");
    assert!(
        spent < window * 3,
        "six never-landing targets shared one {window:?} window but spent {spent:?}"
    );
}

/// The ladder ends at the sweep deadline when the remaining window is
/// shorter than the next backoff: it asks once and does not sleep.
#[test]
fn the_ladder_stops_at_the_sweep_deadline() {
    use std::time::Duration;
    // A one-minute backoff (48s at the shortest jitter) against a
    // one-second window: the first backoff cannot fit however slowly the
    // host schedules the test, so the ask count does not depend on timing.
    let retry = PropagationRetry {
        policy: anodizer_core::retry::RetryPolicy {
            max_attempts: 100,
            base_delay: Duration::from_secs(60),
            max_delay: Duration::from_secs(60),
        },
        budget: Duration::from_secs(1),
        ..PropagationRetry::DEFAULT
    }
    .starting_now(None);
    let ctx = Context::new(Config::default(), ContextOptions::default());
    let log = test_logger(&ctx);
    let asks = Cell::new(0usize);
    let started = std::time::Instant::now();
    let outcome = probe_with_propagation("t", "nowhere", &retry, &log, || {
        asks.set(asks.get() + 1);
        Ok(false)
    });
    assert!(matches!(outcome.landed, Landed::No));
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "the ladder slept a backoff the window had no room for: {:?}",
        started.elapsed()
    );
    assert!(
        !outcome.waited,
        "a target that never became visible did not arrive late"
    );
    assert_eq!(
        asks.get(),
        1,
        "the deadline ends a ladder that 100 attempts would have continued"
    );
}

/// A probe failure that re-asking cannot resolve — a rejected credential,
/// a store that could not be built — must end THAT target immediately
/// instead of spending the sweep's shared window on a fixed answer.
#[test]
fn a_non_retriable_probe_failure_breaks_without_re_asking() {
    /// Drive every probe of one run with a 403 and assert the ladder
    /// asked exactly once. `finding` reads the recorded finding back out
    /// of the run: a required publisher under `not_visible: fail` records
    /// an issue, docker's unverifiable landing a warning.
    fn assert_one_ask(publisher: &str, ctx: &Context, finding: impl Fn(&[String]) -> Vec<String>) {
        let log = test_logger(ctx);
        let asks = Cell::new(0usize);
        let deny = || -> anyhow::Result<bool> {
            asks.set(asks.get() + 1);
            Err(anyhow::Error::new(anodizer_core::retry::HttpError::new(
                std::io::Error::other("403 Forbidden: token lacks publish scope"),
                403,
            )))
        };
        let probes = LandingProbes {
            propagation: FLAKY,
            cargo_index: &|_, _| deny(),
            npm_registry: &|_, _, _| deny(),
            pypi_index: &|_, _| deny(),
            blob_head: &|_| deny(),
            snap_channel_map: &|_, _, _| deny(),
            docker_manifest: &|_| deny().map(|_| None),
        };
        let mut issues = Vec::new();
        run_landing_checks(ctx, &log, &probes, &mut issues, &mut Vec::new());
        assert_eq!(
            asks.get(),
            1,
            "{publisher}: a 403 answers the same on every re-ask"
        );
        let findings = finding(&issues);
        assert_eq!(findings.len(), 1, "{publisher}: {findings:?}");
        assert!(
            findings[0].contains("403 Forbidden"),
            "{publisher}: {findings:?}"
        );
    }

    for (publisher, extra) in [
        ("cargo", cargo_extra(&[("app", "1.0.0")])),
        ("npm", npm_extra(&[("app", "1.0.0")])),
        ("pypi", pypi_extra(&["app-1.0.0-py3-none-any.whl"])),
        ("blob", blob_extra(&["v1/app.tar.gz"])),
        (
            "snapcraft",
            snapcraft_extra(&[("app", "1.0.0", Some("stable"), false)]),
        ),
    ] {
        let report = PublishReport {
            results: vec![result_with(publisher, PublisherOutcome::Succeeded, extra)],
            ..Default::default()
        };
        assert_one_ask(
            publisher,
            &failing_on_not_visible(ctx_with_report(report)),
            |issues| issues.to_vec(),
        );
    }
    // Docker files no publish report, so its one target comes from the
    // artifacts instead, and an unverifiable landing is a warning.
    let (ctx, capture) = ctx_with_pushed_images(&[("ghcr.io/owner/app:1.0.0", None, true)]);
    assert_one_ask("docker", &ctx, |issues| {
        assert!(issues.is_empty(), "{issues:?}");
        capture.warn_messages()
    });
}

fn pypi_extra(filenames: &[&str]) -> PublishEvidenceExtra {
    PublishEvidenceExtra::Pypi(anodizer_core::publish_evidence::PypiExtra {
        pypi_files: filenames
            .iter()
            .map(|f| PypiFileSnapshot {
                filename: f.to_string(),
                platform_tag: "any".to_string(),
                sha256: "0".repeat(64),
                repository: "https://upload.pypi.org/legacy/".to_string(),
                repository_carries_secret: false,
                skipped_existing: false,
            })
            .collect(),
    })
}

#[test]
fn pypi_listed_files_pass_with_recorded_coordinates() {
    let report = PublishReport {
        results: vec![result_with(
            "pypi",
            PublisherOutcome::Succeeded,
            pypi_extra(&[
                "app-1.0.0-py3-none-manylinux_2_28_x86_64.whl",
                "app-1.0.0.tar.gz",
            ]),
        )],
        ..Default::default()
    };
    let (ctx, capture) = ctx_capturing(report);
    let log = test_logger(&ctx);
    let seen = std::cell::RefCell::new(Vec::new());
    let pypi = |repository: &str, filename: &str| {
        assert_eq!(repository, "https://upload.pypi.org/legacy/");
        seen.borrow_mut().push(filename.to_string());
        Ok(true)
    };
    let probes = LandingProbes {
        pypi_index: &pypi,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    let probed = run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert_eq!(probed, 1);
    assert_eq!(
        *seen.borrow(),
        vec![
            "app-1.0.0-py3-none-manylinux_2_28_x86_64.whl".to_string(),
            "app-1.0.0.tar.gz".to_string()
        ],
        "every recorded file is probed by its own name"
    );
    assert!(issues.is_empty(), "{issues:?}");
    assert!(
        statuses(&capture)
            .iter()
            .any(|m| m == "pypi: 2/2 uploaded files listed on pypi.org"),
        "{:?}",
        statuses(&capture)
    );
}

/// The six result lines are one grammar: a singular form for one target,
/// and every host named when several were asked. npm and blob carry a
/// per-target host, so both must sort and dedup the list they print.
#[test]
fn the_npm_result_line_is_singular_for_one_package_and_names_every_registry() {
    let one = PublishReport {
        results: vec![result_with(
            "npm",
            PublisherOutcome::Succeeded,
            npm_extra(&[("app", "1.0.0")]),
        )],
        ..Default::default()
    };
    let (ctx, capture) = ctx_capturing(one);
    let log = test_logger(&ctx);
    let npm = |_: &str, _: &str, _: &str| Ok(true);
    let probes = LandingProbes {
        npm_registry: &npm,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert!(
        statuses(&capture)
            .iter()
            .any(|m| m == "npm: app@1.0.0 visible on registry.npmjs.org"),
        "{:?}",
        statuses(&capture)
    );

    let mut two = npm_extra(&[("app", "1.0.0"), ("app-linux-x64", "1.0.0")]);
    if let PublishEvidenceExtra::Npm(extra) = &mut two {
        extra.npm_targets[1].registry = "https://npm.pkg.github.com".to_string();
    }
    let report = PublishReport {
        results: vec![result_with("npm", PublisherOutcome::Succeeded, two)],
        ..Default::default()
    };
    let (ctx, capture) = ctx_capturing(report);
    let log = test_logger(&ctx);
    let probes = LandingProbes {
        npm_registry: &npm,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert!(
        statuses(&capture).iter().any(|m| m
            == "npm: 2/2 published packages visible on npm.pkg.github.com, \
                registry.npmjs.org"),
        "{:?}",
        statuses(&capture)
    );
}

/// blob was the only publisher with no singular branch, and it named no
/// bucket at all. Its line now reads like its five siblings: one subject,
/// one verb, every host it reached.
#[test]
fn the_blob_result_line_is_singular_for_one_object_and_names_every_bucket() {
    let one = PublishReport {
        results: vec![result_with(
            "blob",
            PublisherOutcome::Succeeded,
            blob_extra(&["v1/app.tar.gz"]),
        )],
        ..Default::default()
    };
    let (ctx, capture) = ctx_capturing(one);
    let log = test_logger(&ctx);
    let head = |_: &BlobTargetSnapshot| Ok(true);
    let probes = LandingProbes {
        blob_head: &head,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert!(
        statuses(&capture)
            .iter()
            .any(|m| m == "blob: v1/app.tar.gz visible in s3://bkt"),
        "{:?}",
        statuses(&capture)
    );

    let mut two = blob_extra(&["v1/app.tar.gz", "v1/app.zip"]);
    if let PublishEvidenceExtra::Blob(extra) = &mut two {
        extra.blob_targets[1].bucket = "mirror".to_string();
    }
    let report = PublishReport {
        results: vec![result_with("blob", PublisherOutcome::Succeeded, two)],
        ..Default::default()
    };
    let (ctx, capture) = ctx_capturing(report);
    let log = test_logger(&ctx);
    let probes = LandingProbes {
        blob_head: &head,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert!(
        statuses(&capture)
            .iter()
            .any(|m| m == "blob: 2/2 uploaded objects visible in s3://bkt, s3://mirror"),
        "{:?}",
        statuses(&capture)
    );
}

/// The result line of a run over `targets` published targets of `publisher`
/// where only the first is visible (none when there is one target), under
/// `not_visible: fail` when `fail` is set.
fn result_line(publisher: &str, targets: usize, fail: bool) -> String {
    let asks = Cell::new(0usize);
    let answer = || -> anyhow::Result<bool> {
        asks.set(asks.get() + 1);
        Ok(targets > 1 && asks.get() == 1)
    };
    let (ctx, capture) = if publisher == "docker" {
        ctx_with_pushed_images(
            &[
                ("ghcr.io/owner/app:1.0.0", None, true),
                ("ghcr.io/owner/app:latest", None, true),
            ][..targets],
        )
    } else {
        let extra = match publisher {
            "cargo" => cargo_extra(&[("app", "1.0.0"), ("lib", "1.0.0")][..targets]),
            "npm" => npm_extra(&[("app", "1.0.0"), ("app-linux-x64", "1.0.0")][..targets]),
            "pypi" => pypi_extra(&["app-1.0.0-py3-none-any.whl", "app-1.0.0.tar.gz"][..targets]),
            "blob" => blob_extra(&["v1/app.tar.gz", "v1/app.zip"][..targets]),
            "snapcraft" => snapcraft_extra(
                &[
                    ("app", "1.0.0", Some("stable"), false),
                    ("tool", "1.0.0", Some("stable"), false),
                ][..targets],
            ),
            other => panic!("no landing probe for {other}"),
        };
        ctx_capturing(PublishReport {
            results: vec![result_with(publisher, PublisherOutcome::Succeeded, extra)],
            ..Default::default()
        })
    };
    let ctx = if fail {
        failing_on_not_visible(ctx)
    } else {
        ctx
    };
    let probes = LandingProbes {
        propagation: PropagationRetry::IMMEDIATE,
        cargo_index: &|_, _| answer(),
        npm_registry: &|_, _, _| answer(),
        pypi_index: &|_, _| answer(),
        blob_head: &|_| answer(),
        snap_channel_map: &|_, _, _| answer(),
        docker_manifest: &|_| answer().map(|seen| seen.then(|| "sha256:aa".to_string())),
    };
    run_landing_checks(
        &ctx,
        &test_logger(&ctx),
        &probes,
        &mut Vec::new(),
        &mut Vec::new(),
    );
    let prefix = format!("{publisher}: ");
    let lines: Vec<String> = statuses(&capture)
        .into_iter()
        .filter(|m| m.starts_with(&prefix))
        .collect();
    assert_eq!(lines.len(), 1, "one result line for {publisher}: {lines:?}");
    lines.into_iter().next().unwrap()
}

/// Assert `publisher`'s result line with one of two targets absent and with
/// its only target absent, under both `not_visible` values.
fn assert_result_lines_count_the_unconfirmed(publisher: &str, one_of_two: &str, none_of_one: &str) {
    for fail in [false, true] {
        assert_eq!(result_line(publisher, 2, fail), one_of_two, "fail: {fail}");
        assert_eq!(result_line(publisher, 1, fail), none_of_one, "fail: {fail}");
    }
}

#[test]
fn the_cargo_result_line_counts_what_it_confirmed_beside_what_it_did_not() {
    assert_result_lines_count_the_unconfirmed(
        "cargo",
        "cargo: 1/2 published crates visible on crates.io index (1 not confirmed)",
        "cargo: 0/1 published crate visible on crates.io index (1 not confirmed)",
    );
}

#[test]
fn the_npm_result_line_counts_what_it_confirmed_beside_what_it_did_not() {
    assert_result_lines_count_the_unconfirmed(
        "npm",
        "npm: 1/2 published packages visible on registry.npmjs.org (1 not confirmed)",
        "npm: 0/1 published package visible on registry.npmjs.org (1 not confirmed)",
    );
}

#[test]
fn the_pypi_result_line_counts_what_it_confirmed_beside_what_it_did_not() {
    assert_result_lines_count_the_unconfirmed(
        "pypi",
        "pypi: 1/2 uploaded files listed on pypi.org (1 not confirmed)",
        "pypi: 0/1 uploaded file listed on pypi.org (1 not confirmed)",
    );
}

#[test]
fn the_blob_result_line_counts_what_it_confirmed_beside_what_it_did_not() {
    assert_result_lines_count_the_unconfirmed(
        "blob",
        "blob: 1/2 uploaded objects visible in s3://bkt (1 not confirmed)",
        "blob: 0/1 uploaded object visible in s3://bkt (1 not confirmed)",
    );
}

#[test]
fn the_snapcraft_result_line_counts_what_it_confirmed_beside_what_it_did_not() {
    assert_result_lines_count_the_unconfirmed(
        "snapcraft",
        "snapcraft: 1/2 uploaded snaps live in the Snap Store channel map (1 not confirmed)",
        "snapcraft: 0/1 uploaded snap live in the Snap Store channel map (1 not confirmed)",
    );
}

#[test]
fn the_docker_result_line_counts_what_it_confirmed_beside_what_it_did_not() {
    assert_result_lines_count_the_unconfirmed(
        "docker",
        "docker: 1/2 pushed images visible on ghcr.io (1 not visible)",
        "docker: 0/1 pushed image visible on ghcr.io (1 not visible)",
    );
}

/// A target that became visible after a wait and one that never answered
/// share one trailing clause, and only the first counts as having waited.
#[test]
fn a_waited_run_with_an_unconfirmed_target_prints_one_trailing_clause() {
    let (ctx, capture) = ctx_capturing(PublishReport {
        results: vec![result_with(
            "npm",
            PublisherOutcome::Succeeded,
            npm_extra(&[("app", "1.0.0"), ("app-linux-x64", "1.0.0")]),
        )],
        ..Default::default()
    });
    let asks = Cell::new(0usize);
    let npm = |_: &str, package: &str, _: &str| {
        asks.set(asks.get() + 1);
        Ok(package == "app" && asks.get() > 1)
    };
    let probes = LandingProbes {
        propagation: FLAKY,
        npm_registry: &npm,
        ..panicking_probes()
    };
    run_landing_checks(
        &ctx,
        &test_logger(&ctx),
        &probes,
        &mut Vec::new(),
        &mut Vec::new(),
    );
    assert!(
        statuses(&capture).iter().any(|m| m
            == "npm: 1/2 published packages visible on registry.npmjs.org \
                (1/2 needed a propagation wait, 1 not confirmed)"),
        "{:?}",
        statuses(&capture)
    );
}

/// A docker tag served at another digest is counted on the result line
/// beside the images that verified.
#[test]
fn the_docker_result_line_counts_a_tag_served_at_another_digest() {
    let (ctx, capture) = ctx_with_pushed_images(&[
        ("ghcr.io/owner/app:1.0.0", Some("sha256:aa"), true),
        ("ghcr.io/owner/app:latest", Some("sha256:aa"), true),
    ]);
    let manifest = |reference: &str| {
        Ok(Some(
            if reference.ends_with(":latest") {
                "sha256:bb"
            } else {
                "sha256:aa"
            }
            .to_string(),
        ))
    };
    let probes = LandingProbes {
        docker_manifest: &manifest,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(
        &ctx,
        &test_logger(&ctx),
        &probes,
        &mut issues,
        &mut Vec::new(),
    );
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert!(
        statuses(&capture)
            .iter()
            .any(|m| m == "docker: 1/2 pushed images visible on ghcr.io (1 at another digest)"),
        "{:?}",
        statuses(&capture)
    );
}

/// A recorded npm registry or PyPI repository whose template does not render
/// in this run is a config fault: the target is not probed, a required
/// publisher's is an issue under either `not_visible` value, and an optional
/// publisher's is a warning.
#[test]
fn a_recorded_url_that_does_not_render_is_an_issue_under_either_setting() {
    const UNSET: &str = "ANODIZER_TEST_LANDING_HOST_NEVER_SET";
    let template = format!("https://{{{{ Env.{UNSET} }}}}/");
    let extras = || {
        let mut npm = npm_extra(&[("app", "1.0.0")]);
        if let PublishEvidenceExtra::Npm(extra) = &mut npm {
            extra.npm_targets[0].registry = template.clone();
            extra.npm_targets[0].registry_carries_secret = true;
        }
        let mut pypi = pypi_extra(&["app-1.0.0.tar.gz"]);
        if let PublishEvidenceExtra::Pypi(extra) = &mut pypi {
            extra.pypi_files[0].repository = template.clone();
            extra.pypi_files[0].repository_carries_secret = true;
        }
        [
            ("npm", npm, "npm: cannot probe app@1.0.0: "),
            ("pypi", pypi, "pypi: cannot probe app-1.0.0.tar.gz: "),
        ]
    };
    for fail in [false, true] {
        for required in [true, false] {
            for (publisher, extra, opening) in extras() {
                let mut result = result_with(publisher, PublisherOutcome::Succeeded, extra);
                result.required = required;
                let (ctx, capture) = ctx_capturing(PublishReport {
                    results: vec![result],
                    ..Default::default()
                });
                let ctx = if fail {
                    failing_on_not_visible(ctx)
                } else {
                    ctx
                };
                let mut issues = Vec::new();
                let mut warnings = Vec::new();
                let probed = run_landing_checks(
                    &ctx,
                    &test_logger(&ctx),
                    &panicking_probes(),
                    &mut issues,
                    &mut warnings,
                );
                let case = format!("{publisher}, fail: {fail}, required: {required}");
                assert_eq!(probed, 0, "{case}: a target with no URL is not probed");
                let (filed, other) = if required {
                    (&issues, &warnings)
                } else {
                    (&warnings, &issues)
                };
                assert!(other.is_empty(), "{case}: {other:?}");
                assert_eq!(filed.len(), 1, "{case}: {filed:?}");
                assert!(
                    filed[0].starts_with(opening) && filed[0].contains(UNSET),
                    "{case}: {filed:?}"
                );
                assert!(
                    !statuses(&capture)
                        .iter()
                        .any(|m| m.starts_with(&format!("{publisher}: "))),
                    "{case}: no result line for a publisher with nothing probed"
                );
            }
        }
    }
}

/// A result line names only the registries it asked: a target whose recorded
/// URL does not render is not probed, so its host stays off the line of the
/// target beside it that was.
#[test]
fn a_result_line_leaves_out_the_host_of_a_target_it_did_not_probe() {
    const UNSET: &str = "ANODIZER_TEST_LANDING_HOST_NEVER_SET";
    let template = format!("https://{{{{ Env.{UNSET} }}}}/");
    let mut npm = npm_extra(&[("app", "1.0.0"), ("app-linux-x64", "1.0.0")]);
    if let PublishEvidenceExtra::Npm(extra) = &mut npm {
        extra.npm_targets[1].registry = template.clone();
        extra.npm_targets[1].registry_carries_secret = true;
    }
    let mut pypi = pypi_extra(&["app-1.0.0.tar.gz", "app-1.0.0-py3-none-any.whl"]);
    if let PublishEvidenceExtra::Pypi(extra) = &mut pypi {
        extra.pypi_files[1].repository = template.clone();
        extra.pypi_files[1].repository_carries_secret = true;
    }
    for (publisher, extra, line, fault) in [
        (
            "npm",
            npm,
            "npm: app@1.0.0 visible on registry.npmjs.org",
            "npm: cannot probe app-linux-x64@1.0.0: ",
        ),
        (
            "pypi",
            pypi,
            "pypi: app-1.0.0.tar.gz listed on pypi.org",
            "pypi: cannot probe app-1.0.0-py3-none-any.whl: ",
        ),
    ] {
        let (ctx, capture) = ctx_capturing(PublishReport {
            results: vec![result_with(publisher, PublisherOutcome::Succeeded, extra)],
            ..Default::default()
        });
        let probes = LandingProbes {
            npm_registry: &|_, _, _| Ok(true),
            pypi_index: &|_, _| Ok(true),
            ..panicking_probes()
        };
        let mut issues = Vec::new();
        let probed = run_landing_checks(
            &ctx,
            &test_logger(&ctx),
            &probes,
            &mut issues,
            &mut Vec::new(),
        );
        assert_eq!(probed, 1, "{publisher}: only the rendered target is probed");
        assert_eq!(issues.len(), 1, "{publisher}: {issues:?}");
        assert!(issues[0].starts_with(fault), "{publisher}: {issues:?}");
        let lines: Vec<String> = statuses(&capture)
            .into_iter()
            .filter(|m| m.starts_with(&format!("{publisher}: ")))
            .collect();
        assert_eq!(lines, vec![line.to_string()], "{publisher}");
    }
}

/// The docker line counts an image the registry did not show, a registry
/// that could not be asked and a tag served at another digest apart, in one
/// trailing clause.
#[test]
fn the_docker_result_line_counts_each_other_answer_apart() {
    let (ctx, capture) = ctx_with_pushed_images(&[
        ("ghcr.io/owner/app:1.0.0", Some("sha256:aa"), true),
        ("ghcr.io/owner/app:absent", Some("sha256:aa"), true),
        ("ghcr.io/owner/app:refused", Some("sha256:aa"), true),
        ("ghcr.io/owner/app:latest", Some("sha256:aa"), true),
    ]);
    let manifest = |reference: &str| {
        if reference.ends_with(":absent") {
            Ok(None)
        } else if reference.ends_with(":refused") {
            Err(anyhow::anyhow!("401 Unauthorized"))
        } else if reference.ends_with(":latest") {
            Ok(Some("sha256:bb".to_string()))
        } else {
            Ok(Some("sha256:aa".to_string()))
        }
    };
    let probes = LandingProbes {
        docker_manifest: &manifest,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    let mut warnings = Vec::new();
    run_landing_checks(
        &ctx,
        &test_logger(&ctx),
        &probes,
        &mut issues,
        &mut warnings,
    );
    assert_eq!(issues.len(), 1, "the digest mismatch alone: {issues:?}");
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(
        statuses(&capture).iter().any(|m| m
            == "docker: 1/4 pushed images visible on ghcr.io \
                (1 not visible, 1 unverifiable, 1 at another digest)"),
        "{:?}",
        statuses(&capture)
    );
}

/// Every landing result line follows one grammar. Asked of the check
/// functions themselves so the seventh probe cannot invent a third shape.
#[test]
fn every_landing_result_line_has_a_singular_branch_and_dedups_its_hosts() {
    use anodizer_core::test_helpers::test_sources::{
        function_bodies, production_half, rust_sources,
    };

    let dir = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src/landing"));
    let texts: Vec<String> = rust_sources(dir)
        .iter()
        .map(|p| std::fs::read_to_string(p).expect("read a landing source"))
        .collect();
    let mut checked = Vec::new();
    for body in texts
        .iter()
        .flat_map(|t| function_bodies(production_half(t)))
    {
        let signature = body.trim_start().lines().next().unwrap_or_default();
        if !signature.contains("fn check_") || !signature.contains("_landing") {
            continue;
        }
        checked.push(signature.to_string());
        assert!(
            body.contains("log.status("),
            "a landing check reports nothing: {signature}"
        );
        assert!(
            body.contains("== 1"),
            "a result line with no singular branch reads `1/1 …` for one \
             target: {signature}"
        );
        // A line whose host comes from a PER-TARGET field must name every
        // one of them, sorted and deduped: naming only the first credits
        // one registry's artifacts to another, and an unsorted list
        // reorders between runs. cargo (the crates.io index) and
        // snapcraft (the Snap Store) name a constant host and stay out.
        let per_target_host = body.contains("registry_host(&t")
            || body.contains("index_host(&t")
            || body.contains("image_registry(&i")
            || body.contains(".bucket");
        if per_target_host {
            assert!(
                body.contains(r#".join(", ")"#)
                    && body.contains(".sort();")
                    && body.contains(".dedup();"),
                "a per-target host list must be joined, sorted and \
                 deduped: {signature}"
            );
        }
    }
    assert_eq!(
        checked.len(),
        6,
        "one check function per landing probe: {checked:?}"
    );
}

/// One image the probe could not reach is a warning, not a finding, so the
/// run passes — and the images that DID verify are still reported.
#[test]
fn an_unverifiable_image_does_not_silence_the_verified_ones() {
    let (ctx, capture) = ctx_with_pushed_images(&[
        ("ghcr.io/owner/app:1.0.0", None, true),
        ("private.example.com/owner/app:1.0.0", None, true),
    ]);
    let log = test_logger(&ctx);
    let manifest = |reference: &str| {
        if reference.starts_with("ghcr.io") {
            Ok(Some("sha256:aa".to_string()))
        } else {
            Err(anyhow::anyhow!("401 Unauthorized"))
        }
    };
    let probes = LandingProbes {
        docker_manifest: &manifest,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert!(issues.is_empty(), "{issues:?}");
    assert!(
        statuses(&capture).iter().any(|m| m
            == "docker: 1/2 pushed images visible on ghcr.io, \
                private.example.com (1 unverifiable)"),
        "{:?}",
        statuses(&capture)
    );
}

/// A run that both waited for propagation and could not reach one
/// registry says so in ONE trailing clause — two parentheticals in a row
/// read as two separate results.
#[test]
fn a_waited_docker_run_with_an_unverifiable_image_prints_one_trailing_clause() {
    let (ctx, capture) = ctx_with_pushed_images(&[
        ("ghcr.io/owner/app:1.0.0", None, true),
        ("private.example.com/owner/app:1.0.0", None, true),
    ]);
    let log = test_logger(&ctx);
    let asks = std::cell::Cell::new(0usize);
    let manifest = |reference: &str| {
        if reference.starts_with("ghcr.io") {
            asks.set(asks.get() + 1);
            // Absent on the first ask, served on the second: the shape of
            // a registry that has accepted a push but not yet serves it.
            Ok((asks.get() > 1).then(|| "sha256:aa".to_string()))
        } else {
            Err(anyhow::anyhow!("401 Unauthorized"))
        }
    };
    let probes = LandingProbes {
        propagation: PropagationRetry::immediate_attempts(3),
        docker_manifest: &manifest,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert!(issues.is_empty(), "{issues:?}");
    assert!(
        statuses(&capture).iter().any(|m| m
            == "docker: 1/2 pushed images visible on ghcr.io, \
                private.example.com (1/2 needed a propagation wait, 1 \
                unverifiable)"),
        "{:?}",
        statuses(&capture)
    );
}

/// One uploaded file reads as itself, not as `1/1 uploaded file(s)`, and a
/// run that uploaded to two indexes names both rather than crediting every
/// file to the first.
#[test]
fn the_pypi_result_line_is_singular_for_one_file_and_names_every_index() {
    let one = PublishReport {
        results: vec![result_with(
            "pypi",
            PublisherOutcome::Succeeded,
            pypi_extra(&["app-1.0.0.tar.gz"]),
        )],
        ..Default::default()
    };
    let (ctx, capture) = ctx_capturing(one);
    let log = test_logger(&ctx);
    let pypi = |_: &str, _: &str| Ok(true);
    let probes = LandingProbes {
        pypi_index: &pypi,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert!(
        statuses(&capture)
            .iter()
            .any(|m| m == "pypi: app-1.0.0.tar.gz listed on pypi.org"),
        "{:?}",
        statuses(&capture)
    );

    let mut two = pypi_extra(&["app-1.0.0.tar.gz", "app-1.0.0-py3-none-any.whl"]);
    if let PublishEvidenceExtra::Pypi(extra) = &mut two {
        extra.pypi_files[1].repository = "https://test.pypi.org/legacy/".to_string();
    }
    let report = PublishReport {
        results: vec![result_with("pypi", PublisherOutcome::Succeeded, two)],
        ..Default::default()
    };
    let (ctx, capture) = ctx_capturing(report);
    let log = test_logger(&ctx);
    let probes = LandingProbes {
        pypi_index: &pypi,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert!(
        statuses(&capture)
            .iter()
            .any(|m| m == "pypi: 2/2 uploaded files listed on pypi.org, test.pypi.org"),
        "{:?}",
        statuses(&capture)
    );
}

#[test]
fn pypi_unlisted_file_is_an_issue_naming_the_filename() {
    let report = PublishReport {
        results: vec![result_with(
            "pypi",
            PublisherOutcome::Succeeded,
            pypi_extra(&["app-1.0.0-py3-none-win_amd64.whl", "app-1.0.0.tar.gz"]),
        )],
        ..Default::default()
    };
    let ctx = failing_on_not_visible(ctx_with_report(report));
    let log = test_logger(&ctx);
    let pypi = |_: &str, filename: &str| Ok(filename.ends_with(".tar.gz"));
    let probes = LandingProbes {
        pypi_index: &pypi,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert_eq!(issues.len(), 1);
    assert!(
        issues[0].contains("app-1.0.0-py3-none-win_amd64.whl")
            && issues[0].contains("is not listed on pypi.org"),
        "a partial upload names the missing wheel: {issues:?}"
    );
}

#[test]
fn pypi_indeterminate_probe_is_a_distinct_issue_not_unlisted() {
    // A PyPI filename is a permanent index slot that can never be
    // re-uploaded, so an index that could not be consulted must never be
    // reported as an absence.
    let report = PublishReport {
        results: vec![result_with(
            "pypi",
            PublisherOutcome::Succeeded,
            pypi_extra(&["app-1.0.0.tar.gz"]),
        )],
        ..Default::default()
    };
    let ctx = failing_on_not_visible(ctx_with_report(report));
    let log = test_logger(&ctx);
    let pypi = |_: &str, _: &str| anyhow::bail!("502 Bad Gateway: index down");
    let probes = LandingProbes {
        propagation: FLAKY,
        pypi_index: &pypi,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert_eq!(issues.len(), 1);
    assert!(
        issues[0].contains("could not confirm app-1.0.0.tar.gz")
            && !issues[0].contains("is not listed"),
        "{issues:?}"
    );
}

#[test]
fn pypi_probe_retries_a_propagating_index() {
    let report = PublishReport {
        results: vec![result_with(
            "pypi",
            PublisherOutcome::Succeeded,
            pypi_extra(&["app-1.0.0.tar.gz"]),
        )],
        ..Default::default()
    };
    let ctx = ctx_with_report(report);
    let log = test_logger(&ctx);
    let answers = scripted(vec![Some(false), Some(false), Some(true)]);
    let pypi = |_: &str, _: &str| answers();
    let probes = LandingProbes {
        propagation: FLAKY,
        pypi_index: &pypi,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert!(issues.is_empty(), "{issues:?}");
}

#[test]
fn pypi_probe_error_then_success_is_not_an_issue() {
    let report = PublishReport {
        results: vec![result_with(
            "pypi",
            PublisherOutcome::Succeeded,
            pypi_extra(&["app-1.0.0.tar.gz"]),
        )],
        ..Default::default()
    };
    let ctx = ctx_with_report(report);
    let log = test_logger(&ctx);
    let answers = scripted(vec![None, Some(true)]);
    let pypi = |_: &str, _: &str| answers();
    let probes = LandingProbes {
        propagation: FLAKY,
        pypi_index: &pypi,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert!(issues.is_empty(), "{issues:?}");
}

/// A propagation wait is the expected case, so nothing about it may reach
/// default-verbosity output as a warning; under `-v` the ladder's own
/// per-attempt lines come back.
#[test]
fn the_propagation_ladder_is_silent_at_default_and_speaks_under_verbose() {
    let report = || PublishReport {
        results: vec![result_with(
            "npm",
            PublisherOutcome::Succeeded,
            npm_extra(&[("demo", "1.0.0")]),
        )],
        ..Default::default()
    };

    let (ctx, quiet) = ctx_capturing(report());
    let answers = scripted(vec![Some(false), Some(true)]);
    let npm = |_: &str, _: &str, _: &str| answers();
    let probes = LandingProbes {
        propagation: FLAKY,
        npm_registry: &npm,
        ..panicking_probes()
    };
    run_landing_checks(
        &ctx,
        &test_logger(&ctx),
        &probes,
        &mut Vec::new(),
        &mut Vec::new(),
    );
    assert_eq!(
        quiet.warn_count(),
        0,
        "default verbosity must carry no warning: {:?}",
        quiet.warn_messages()
    );

    let capture = anodizer_core::log::LogCapture::new();
    let mut verbose = Context::new(
        Config::default(),
        ContextOptions {
            verbose: true,
            ..Default::default()
        },
    );
    verbose.set_publish_report(report());
    verbose.with_log_capture(capture.clone());
    let answers = scripted(vec![Some(false), Some(true)]);
    let npm = |_: &str, _: &str, _: &str| answers();
    let probes = LandingProbes {
        propagation: FLAKY,
        npm_registry: &npm,
        ..panicking_probes()
    };
    run_landing_checks(
        &verbose,
        &test_logger(&verbose),
        &probes,
        &mut Vec::new(),
        &mut Vec::new(),
    );
    assert!(
        capture
            .warn_messages()
            .iter()
            .any(|m| m.contains("npm: demo@1.0.0 landing probe on registry.npmjs.org")),
        "under -v the ladder names each attempt: {:?}",
        capture.warn_messages()
    );
}

/// Every probe on [`LandingProbes`] is asked through
/// [`probe_with_propagation`] — a probe called directly would get its own
/// window (or none) and drift from the sweep's single bound.
/// See `.claude/rules/landing-probes-propagation.md`.
/// A registry that has accepted a push does not always serve the tag on
/// the next request — the same propagation the npm and crates.io probes
/// wait out.
#[test]
fn docker_probe_retries_until_the_registry_serves_the_tag() {
    let (ctx, capture) = ctx_with_pushed_images(&[("ghcr.io/owner/app:1.0.0", None, true)]);
    let log = test_logger(&ctx);
    let asks = Cell::new(0usize);
    let docker = |_: &str| -> anyhow::Result<Option<String>> {
        asks.set(asks.get() + 1);
        Ok((asks.get() >= 3).then(|| "sha256:aaa".to_string()))
    };
    let probes = LandingProbes {
        propagation: FLAKY,
        docker_manifest: &docker,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    let probed = run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert!(issues.is_empty(), "{issues:?}");
    assert_eq!(probed, 1);
    assert_eq!(
        capture.warn_count(),
        0,
        "waiting out propagation is not a defect: {:?}",
        capture.warn_messages()
    );
    let lines = statuses(&capture);
    assert!(
        lines.iter().any(|m| m.starts_with(
            "docker: ghcr.io/owner/app:1.0.0 visible on ghcr.io (1/1 needed a propagation wait"
        )),
        "the result line carries the propagation count: {lines:?}"
    );
}

#[test]
fn docker_probe_reports_the_absence_once_the_window_closes() {
    let (ctx, _capture) = ctx_with_pushed_images(&[("ghcr.io/owner/app:1.0.0", None, true)]);
    let ctx = failing_on_not_visible(ctx);
    let log = test_logger(&ctx);
    let docker = |_: &str| Ok(None);
    let probes = LandingProbes {
        propagation: FLAKY,
        docker_manifest: &docker,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert_eq!(
        issues,
        vec![
            "docker: ghcr.io/owner/app:1.0.0 reported pushed but is not visible on ghcr.io"
                .to_string()
        ]
    );
}

/// A registry that could not be consulted is unverifiable, not absent: a
/// pushed tag behind a credential the probe lacks is still live for
/// everyone holding one. It is recorded as a warning and never fails the
/// release, the way an optional publisher's landing finding is — a fatal
/// verdict here would strand the one-way-door publishers downstream.
#[test]
fn docker_probe_reports_an_unreachable_registry_as_unverifiable() {
    let (ctx, capture) = ctx_with_pushed_images(&[("ghcr.io/owner/app:1.0.0", None, true)]);
    let log = test_logger(&ctx);
    let docker =
        |_: &str| -> anyhow::Result<Option<String>> { anyhow::bail!("connection reset by peer") };
    let probes = LandingProbes {
        propagation: FLAKY,
        docker_manifest: &docker,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert!(
        issues.is_empty(),
        "an unanswerable registry is not a gate: {issues:?}"
    );
    let warnings = capture.warn_messages();
    assert!(
        warnings.iter().any(|m| m.starts_with(
            "unverifiable docker landing not gating the release — docker: could not confirm \
             ghcr.io/owner/app:1.0.0 on ghcr.io: connection reset"
        )),
        "the finding is still recorded: {warnings:?}"
    );
}

/// An operator who told this leg to leave the registry alone gets no
/// probe, even when the rehydrated manifest still carries the pushed
/// markers of the leg that did push.
#[test]
fn a_deselected_docker_publisher_is_not_probed() {
    for opts in [
        ContextOptions {
            skip_stages: vec!["docker".to_string()],
            ..Default::default()
        },
        ContextOptions {
            publisher_allowlist: vec!["cargo".to_string()],
            ..Default::default()
        },
    ] {
        let (base, _capture) = ctx_with_pushed_images(&[("ghcr.io/owner/app:1.0.0", None, true)]);
        let mut ctx = Context::new(Config::default(), opts);
        for artifact in base.artifacts.all() {
            ctx.artifacts.add(artifact.clone());
        }
        let log = test_logger(&ctx);
        let mut issues = Vec::new();
        let probed = run_landing_checks(
            &ctx,
            &log,
            &panicking_probes(),
            &mut issues,
            &mut Vec::new(),
        );
        assert_eq!(probed, 0, "a deselected publisher is not probed");
        assert!(issues.is_empty(), "{issues:?}");
    }
}

/// A tag serving other content answers the same way every time, so the
/// ladder ends after one re-ask instead of spending the window every
/// other target of the sweep is queued behind.
#[test]
fn a_tag_serving_a_different_digest_stops_after_one_re_ask() {
    let (ctx, _capture) =
        ctx_with_pushed_images(&[("ghcr.io/owner/app:1.0.0", Some("sha256:aaa"), true)]);
    let log = test_logger(&ctx);
    let asks = Cell::new(0usize);
    let docker = |_: &str| -> anyhow::Result<Option<String>> {
        asks.set(asks.get() + 1);
        Ok(Some("sha256:bbb".to_string()))
    };
    let probes = LandingProbes {
        propagation: PropagationRetry::immediate_attempts(8),
        docker_manifest: &docker,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert_eq!(asks.get(), 2, "one ask, one re-ask, then the fixed answer");
    assert_eq!(
        issues,
        vec![
            "docker: ghcr.io/owner/app:1.0.0 was pushed as sha256:aaa but ghcr.io serves \
             sha256:bbb"
                .to_string()
        ]
    );
}

/// A run can push to several registries, so the counted result line names
/// every one it asked rather than crediting them all to the first.
#[test]
fn the_docker_result_line_names_every_registry_it_probed() {
    let (ctx, capture) = ctx_with_pushed_images(&[
        ("ghcr.io/owner/app:1.0.0", None, true),
        ("registry.example/owner/app:1.0.0", None, true),
    ]);
    let log = test_logger(&ctx);
    let docker = |_: &str| Ok(Some("sha256:aaa".to_string()));
    let probes = LandingProbes {
        propagation: PropagationRetry::IMMEDIATE,
        docker_manifest: &docker,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert!(issues.is_empty(), "{issues:?}");
    let lines = statuses(&capture);
    assert!(
        lines
            .iter()
            .any(|m| m == "docker: 2/2 pushed images visible on ghcr.io, registry.example"),
        "{lines:?}"
    );
}

/// An error followed by a success is propagation, not a finding.
#[test]
fn a_docker_probe_error_then_success_is_not_an_issue() {
    let (ctx, capture) = ctx_with_pushed_images(&[("ghcr.io/owner/app:1.0.0", None, true)]);
    let log = test_logger(&ctx);
    let asks = Cell::new(0usize);
    let docker = |_: &str| -> anyhow::Result<Option<String>> {
        asks.set(asks.get() + 1);
        if asks.get() == 1 {
            anyhow::bail!("connection reset by peer");
        }
        Ok(Some("sha256:aaa".to_string()))
    };
    let probes = LandingProbes {
        propagation: FLAKY,
        docker_manifest: &docker,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert!(issues.is_empty(), "{issues:?}");
    assert_eq!(capture.warn_count(), 0, "{:?}", capture.warn_messages());
}

/// A tag that resolves to content the run did not push is a different
/// defect from an absent tag, and a presence-only question would pass it.
#[test]
fn a_tag_serving_a_different_digest_is_reported_as_a_mismatch() {
    let (ctx, _capture) =
        ctx_with_pushed_images(&[("ghcr.io/owner/app:1.0.0", Some("sha256:aaa"), true)]);
    let log = test_logger(&ctx);
    let docker = |_: &str| Ok(Some("sha256:bbb".to_string()));
    let probes = LandingProbes {
        propagation: FLAKY,
        docker_manifest: &docker,
        ..panicking_probes()
    };
    let mut issues = Vec::new();
    run_landing_checks(&ctx, &log, &probes, &mut issues, &mut Vec::new());
    assert_eq!(
        issues,
        vec![
            "docker: ghcr.io/owner/app:1.0.0 was pushed as sha256:aaa but ghcr.io serves \
             sha256:bbb"
                .to_string()
        ]
    );
}

/// An image the run built but never pushed — a snapshot, a dry run, a
/// `skip_push:` manifest, or an unpushed image rehydrated from the
/// preserved manifest — is not a landing target.
#[test]
fn an_image_that_was_never_pushed_is_not_probed() {
    let (ctx, _capture) = ctx_with_pushed_images(&[("ghcr.io/owner/app:1.0.0", None, false)]);
    let log = test_logger(&ctx);
    let mut issues = Vec::new();
    let probed = run_landing_checks(
        &ctx,
        &log,
        &panicking_probes(),
        &mut issues,
        &mut Vec::new(),
    );
    assert_eq!(probed, 0);
    assert!(issues.is_empty(), "{issues:?}");
}

/// `PropagationRetry::DEFAULT` carries no anchor, so a caller that hands
/// it to a sweep unanchored gives every probe an attempt-count ladder with
/// no shared wall-clock bound.
#[test]
fn the_default_propagation_window_is_always_anchored_before_use() {
    use anodizer_core::test_helpers::test_sources::{
        function_bodies, production_half, rust_sources,
    };

    let src = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src"));
    let mut users = 0usize;
    for source in rust_sources(src) {
        let text = std::fs::read_to_string(&source).expect("read source");
        for body in function_bodies(production_half(&text)) {
            // Reading one field off the constant (the no-sleep window
            // borrows its budget) takes no window and needs no anchor.
            let uses = body.replace("PropagationRetry::DEFAULT.budget", "");
            if !uses.contains("PropagationRetry::DEFAULT") {
                continue;
            }
            users += 1;
            assert!(
                body.contains("starting_now"),
                "{}: {} uses PropagationRetry::DEFAULT without anchoring it",
                source.display(),
                body.trim_start().lines().next().unwrap_or_default()
            );
        }
    }
    assert_eq!(
        users, 1,
        "the sweep anchors the window once, in VerifyReleaseStage::run"
    );
}

#[test]
fn every_landing_probe_is_asked_through_the_propagation_helper() {
    use anodizer_core::test_helpers::test_sources::{
        function_bodies, production_half, rust_sources,
    };

    let src = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/src"));
    let landing = std::fs::read_to_string(src.join("landing/mod.rs")).expect("read landing/mod.rs");

    // The probe fields, read off the struct itself so a new probe joins
    // the population without anyone remembering to list it here.
    let fields: Vec<String> = landing
        .split("pub struct LandingProbes<'a> {")
        .nth(1)
        .expect("LandingProbes is declared here")
        .split("\n}")
        .next()
        .expect("the struct body ends")
        .lines()
        .filter_map(|l| l.trim().strip_prefix("pub "))
        .filter_map(|l| l.split(':').next())
        .filter(|f| *f != "propagation")
        .map(str::to_string)
        .collect();
    assert_eq!(
        fields.len(),
        6,
        "the probed publishers are cargo, npm, pypi, blob, snapcraft and docker: {fields:?}"
    );

    let mut askers = Vec::new();
    for source in rust_sources(src) {
        let text = std::fs::read_to_string(&source).expect("read source");
        for body in function_bodies(production_half(&text)) {
            let asked: Vec<&String> = fields
                .iter()
                .filter(|f| body.contains(&format!("probes.{f}")))
                .collect();
            if asked.is_empty() {
                continue;
            }
            let name = body.trim_start().lines().next().unwrap_or_default();
            assert!(
                body.contains("probe_with_propagation"),
                "{}: {name} asks {asked:?} outside the propagation helper",
                source.display()
            );
            askers.extend(asked.into_iter().cloned());
        }
    }
    askers.sort();
    askers.dedup();
    let mut declared = fields.clone();
    declared.sort();
    assert_eq!(
        askers, declared,
        "every declared probe must have a caller that asks it"
    );
}
