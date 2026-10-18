//! A top-level artifactory entry whose `ids:` select two crates uploads, at
//! publish time, only the artifacts of the crates whose own gate admits the
//! entry, in every config mode and run shape, and its row says which crates
//! ran and which were gated off.

use crate::PublishStage;
use anodizer_core::artifact::{Artifact, ArtifactKind};
use anodizer_core::config::{ArtifactoryConfig, ReleaseConfig};
use anodizer_core::context::ContextOptions;
use anodizer_core::publish_report::SkipReason;
use anodizer_core::test_helpers::scripted_responder::{ScriptedRoute, spawn_scripted_responder};
use anodizer_core::test_helpers::tag_families::{
    SCOPE_MODES, scope_mode_config, scope_mode_ctx, two_family_repo,
};
use anodizer_core::{Publisher, PublisherOutcome};
use std::time::Duration;

/// A run shape: the `--crate` selection, and whether `app` holds no tag and
/// the run is a dry run.
#[derive(Clone, Copy, Debug)]
enum Shape {
    App,
    Core,
    BothTagged,
    UntaggedDryRun,
}

/// What one run left: the PUT paths the server saw, each row as
/// `(crate, outcome)`, and every captured line.
struct Ran {
    puts: Vec<String>,
    rows: Vec<(Option<String>, PublisherOutcome)>,
    lines: Vec<String>,
}

fn route(method: &'static str, path: &'static str, status: &'static str) -> ScriptedRoute {
    ScriptedRoute {
        method,
        path_pattern: path,
        response: status,
        times: None,
    }
}

fn run(mode: &str, shape: Shape) -> Ran {
    const NOT_FOUND: &str = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
    const CREATED: &str = "HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n";
    let (addr, recorded) = spawn_scripted_responder(vec![
        route("HEAD", "/art/app.tar.gz", NOT_FOUND),
        route("PUT", "/art/app.tar.gz", CREATED),
        route("HEAD", "/art/core.tar.gz", NOT_FOUND),
        route("PUT", "/art/core.tar.gz", CREATED),
    ]);
    let repo = two_family_repo();
    let dist = tempfile::tempdir().expect("dist");
    let untagged = matches!(shape, Shape::UntaggedDryRun);
    let mut config = scope_mode_config(mode, |c| {
        if untagged && mode == "per-crate" && c.name == "app" {
            c.tag_template = Some("never-v{{ .Version }}".to_string());
            c.release = Some(ReleaseConfig::default());
        }
    });
    config.dist = dist.path().to_path_buf();
    config.retry = Some(anodizer_core::config::RetryConfig {
        attempts: 1,
        delay: anodizer_core::config::HumanDuration(Duration::from_millis(1)),
        max_delay: anodizer_core::config::HumanDuration(Duration::from_millis(2)),
        max_elapsed: None,
    });
    config.artifactories = Some(vec![ArtifactoryConfig {
        name: Some("art".to_string()),
        ids: Some(vec!["app".to_string(), "core".to_string()]),
        if_condition: Some(r#"{{ eq .Version "2.0.0" }}"#.to_string()),
        target: Some(format!("http://{addr}/art/")),
        username: Some("deployer".to_string()),
        password: Some("hunter2".to_string()),
        ..Default::default()
    }]);
    let selected_crates = match shape {
        Shape::App => vec!["app".to_string()],
        Shape::Core => vec!["core".to_string()],
        Shape::BothTagged | Shape::UntaggedDryRun => Vec::new(),
    };
    let mut ctx = scope_mode_ctx(
        repo.path(),
        config,
        ContextOptions {
            dry_run: untagged,
            selected_crates,
            ..Default::default()
        },
    );
    let capture = anodizer_core::log::LogCapture::new();
    ctx.with_log_capture(capture.clone());
    let core = if mode == "single" { "app" } else { "core" };
    for (krate, file) in [("app", "app.tar.gz"), (core, "core.tar.gz")] {
        let path = dist.path().join(file);
        std::fs::write(&path, file).expect("artifact");
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Archive,
            path,
            name: file.to_string(),
            target: None,
            crate_name: krate.to_string(),
            metadata: [("id".to_string(), krate.to_string())].into(),
            size: None,
        });
    }
    let publishers: Vec<Box<dyn Publisher>> =
        vec![Box::new(crate::artifactory::ArtifactoryPublisher::new())];
    let log = ctx.logger("publish-test");
    let _ = PublishStage::run_publish_pipeline(&mut ctx, &log, &publishers);
    let rows = ctx
        .publish_report()
        .map(|r| {
            r.results
                .iter()
                .map(|row| (row.crate_name.clone(), row.outcome.clone()))
                .collect()
        })
        .unwrap_or_default();
    let puts = recorded
        .lock()
        .expect("recorder")
        .iter()
        .filter(|e| e.method == "PUT")
        .map(|e| e.path.clone())
        .collect();
    let lines = capture.all_messages().into_iter().map(|(_, m)| m).collect();
    Ran { puts, rows, lines }
}

fn config_skipped() -> PublisherOutcome {
    PublisherOutcome::Skipped(SkipReason::ConfigSkipped)
}

#[test]
fn a_top_level_entry_uploads_only_the_artifacts_of_the_crates_its_gate_admits_in_every_mode() {
    for mode in SCOPE_MODES {
        let shapes: &[Shape] = if mode == "single" {
            &[Shape::App, Shape::BothTagged, Shape::UntaggedDryRun]
        } else {
            &[
                Shape::App,
                Shape::Core,
                Shape::BothTagged,
                Shape::UntaggedDryRun,
            ]
        };
        for &shape in shapes {
            let ran = run(mode, shape);
            println!(
                "== {mode} {shape:?}\nPUTs: {:?}\nrows: {:?}\n{}\n",
                ran.puts,
                ran.rows,
                ran.lines.join("\n")
            );
            let per_crate = mode == "per-crate";
            match (per_crate, shape) {
                (true, Shape::App) => {
                    assert_eq!(ran.puts, vec!["/art/app.tar.gz"], "{mode} {shape:?}");
                    assert!(
                        matches!(ran.rows.as_slice(), [(_, PublisherOutcome::Succeeded)]),
                        "{mode} {shape:?}: {:?}",
                        ran.rows
                    );
                }
                (true, Shape::BothTagged) => {
                    assert_eq!(ran.puts, vec!["/art/app.tar.gz"], "{mode} {shape:?}");
                    assert_eq!(
                        ran.rows,
                        vec![
                            (Some("app".to_string()), PublisherOutcome::Succeeded),
                            (Some("core".to_string()), config_skipped()),
                        ],
                        "{mode} {shape:?}"
                    );
                    let skip = "skipped artifactory entry 'art' for crate 'core' — `if` condition evaluated falsy";
                    assert!(
                        ran.lines.iter().any(|l| l == skip),
                        "{mode} {shape:?}: {:#?}",
                        ran.lines
                    );
                }
                (true, Shape::UntaggedDryRun) => {
                    assert!(
                        ran.puts.is_empty(),
                        "{mode} {shape:?}: a dry run sends nothing"
                    );
                    let warning = anodizer_core::entry_gate::untagged_gate_warning("app");
                    assert_eq!(
                        ran.lines.iter().filter(|l| **l == warning).count(),
                        1,
                        "{mode} {shape:?}: {:#?}",
                        ran.lines
                    );
                    assert!(
                        ran.lines
                            .iter()
                            .any(|l| l.contains("app.tar.gz") && l.contains("(dry-run)")),
                        "{mode} {shape:?}: app's gate reads active: {:#?}",
                        ran.lines
                    );
                    assert!(
                        !ran.lines
                            .iter()
                            .any(|l| l.contains("core.tar.gz") && l.contains("(dry-run)")),
                        "{mode} {shape:?}: core's gate is off: {:#?}",
                        ran.lines
                    );
                }
                _ => {
                    assert!(ran.puts.is_empty(), "{mode} {shape:?}: {:?}", ran.puts);
                    assert!(
                        ran.rows.iter().all(|(_, o)| *o == config_skipped()),
                        "{mode} {shape:?}: {:?}",
                        ran.rows
                    );
                }
            }
        }
    }
}
