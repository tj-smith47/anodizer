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
    plan: Vec<String>,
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
    run_with(mode, shape, r#"{{ eq .Version "2.0.0" }}"#, false)
}

/// [`run`] under the entry gate `gate`; with `plan`, the reconcile sweep
/// runs first and its rows are kept, as `release` prints them before the
/// publish pass.
fn run_with(mode: &str, shape: Shape, gate: &str, plan: bool) -> Ran {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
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
        if_condition: Some(gate.to_string()),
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
    let plan = if plan {
        crate::reconcile_report::ReconcileReport::probe_selected(&publishers, &mut ctx)
            .entry_rows()
            .into_iter()
            .map(|(_, text)| text)
            .collect()
    } else {
        Vec::new()
    };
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
    Ran {
        plan,
        puts,
        rows,
        lines,
    }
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

/// A publisher whose every entry its gates turn off for the selected crate
/// is not probed by the reconcile sweep: its plan row reads `inactive`, in
/// the same column as a probed row, and the publish pass skips it on the same
/// answer. `--crate core` of a per-crate workspace and `--crate app` of a
/// lockstep one (where `CrateName` is empty) both leave the
/// `eq .CrateName "app"` entry off; `--crate app` of a per-crate workspace
/// probes and uploads it.
#[test]
fn a_publisher_its_gates_turn_off_is_planned_inactive_and_not_probed() {
    let gate = r#"{{ eq .CrateName "app" }}"#;
    for (mode, shape) in [("per-crate", Shape::Core), ("lockstep", Shape::App)] {
        let ran = run_with(mode, shape, gate, true);
        assert_eq!(
            ran.plan,
            vec!["artifactory  inactive — skipped by its gates".to_string()],
            "{mode} {shape:?}"
        );
        assert!(ran.puts.is_empty(), "{mode} {shape:?}: {:?}", ran.puts);
        assert!(
            !ran.rows.is_empty() && ran.rows.iter().all(|(_, o)| *o == config_skipped()),
            "{mode} {shape:?}: {:?}",
            ran.rows
        );
    }
    let ran = run_with("per-crate", Shape::App, gate, true);
    assert_eq!(
        ran.plan,
        vec!["artifactory  absent — will publish".to_string()]
    );
    assert_eq!(ran.puts, vec!["/art/app.tar.gz".to_string()]);
}

/// A run that builds a subset of the targets (the fixture: `core` builds
/// only `aarch64-apple-darwin`, `app` only `x86_64-unknown-linux-gnu`,
/// `--targets x86_64-unknown-linux-gnu`) plans the packed entry under the
/// owner the publish reads: `core` builds nothing in this run, so `app`
/// owns the entry at both times and the `eq .CrateName "app"` entry is
/// planned active, under `--targets` and `--single-target`, in every
/// config mode.
#[test]
fn a_packed_entrys_owner_under_a_target_subset_is_the_same_in_the_plan_and_the_publish() {
    use anodizer_core::config::{HomebrewCoreConfig, NpmConfig, PypiConfig};
    use anodizer_core::partial::PartialTarget;
    const LINUX: &str = "x86_64-unknown-linux-gnu";
    let gate = r#"{{ eq .CrateName "app" }}"#.to_string();
    let repo = two_family_repo();
    for mode in SCOPE_MODES {
        for flag in ["--targets", "--single-target"] {
            let mut config = scope_mode_config(mode, |c| {
                let target = if c.name == "core" {
                    "aarch64-apple-darwin"
                } else {
                    LINUX
                };
                c.builds = Some(vec![anodizer_core::config::BuildConfig {
                    binary: Some(c.name.clone()),
                    targets: Some(vec![target.to_string()]),
                    ..Default::default()
                }]);
            });
            config.npms = Some(vec![NpmConfig {
                name: Some("@o/demo".to_string()),
                if_condition: Some(gate.clone()),
                ..Default::default()
            }]);
            config.pypis = Some(vec![PypiConfig {
                name: Some("demo".to_string()),
                if_condition: Some(gate.clone()),
                ..Default::default()
            }]);
            config.homebrew_cores = Some(vec![HomebrewCoreConfig {
                name: Some("demo".to_string()),
                if_condition: Some(gate.clone()),
                ..Default::default()
            }]);
            let options = || match flag {
                "--targets" => ContextOptions {
                    partial_target: Some(PartialTarget::Targets(vec![LINUX.to_string()])),
                    ..Default::default()
                },
                _ => ContextOptions {
                    single_target: Some(LINUX.to_string()),
                    ..Default::default()
                },
            };
            let plan = scope_mode_ctx(repo.path(), config.clone(), options());
            let mut publish = scope_mode_ctx(repo.path(), config, options());
            for (kind, file) in [
                (ArtifactKind::Archive, "app.tar.gz".to_string()),
                (ArtifactKind::Binary, "app".to_string()),
            ] {
                publish.artifacts.add(Artifact {
                    kind,
                    path: std::path::PathBuf::from(format!("dist/{file}")),
                    name: file,
                    target: Some(LINUX.to_string()),
                    crate_name: "app".to_string(),
                    metadata: Default::default(),
                    size: None,
                });
            }
            for publisher in [
                Box::new(crate::npm::NpmPublisher::new()) as Box<dyn Publisher>,
                Box::new(crate::pypi::publisher::PypiPublisher::new()),
                Box::new(crate::homebrew_core::publisher::HomebrewCorePublisher::new()),
            ] {
                let case = format!("{} {mode} {flag}", publisher.name());
                let planned = publisher.config_fully_inactive(&plan);
                let published = publisher.config_fully_inactive(&publish);
                assert_eq!(
                    planned, published,
                    "{case}: the plan and the publish disagree"
                );
                assert!(!planned, "{case}: app owns the entry, so it is active");
            }
        }
    }
}

/// The preflight page quotes the inactive plan row the sweep prints for the
/// `--crate core` run above, byte for byte.
#[test]
fn the_inactive_reconcile_row_quoted_in_the_preflight_docs_is_what_the_sweep_prints() {
    let page = anodizer_core::test_helpers::docs_pages::read_docs_page("general/preflight.md");
    let quoted: Vec<&str> = page
        .lines()
        .filter_map(|l| l.strip_prefix("   • "))
        .filter(|l| l.contains("inactive — "))
        .collect();
    let ran = run_with(
        "per-crate",
        Shape::Core,
        r#"{{ eq .CrateName "app" }}"#,
        true,
    );
    let printed: Vec<&str> = ran.plan.iter().map(String::as_str).collect();
    assert_eq!(quoted, printed);
}

/// A packed entry (npm, PyPI, homebrew-core) whose gate reads `.CrateName`
/// is gated under its owner, and the plan made before the builds run
/// (preflight's reconcile, with no artifact registered) reads the owner the
/// publish reads once the selected crates' artifacts exist: `--crate app` of
/// a lockstep or per-crate repository makes `app` the owner at both times,
/// so the `eq .CrateName "app"` entry is planned active and publishes; a run
/// of both crates or of `core` alone leaves it off at both times.
#[test]
fn a_packed_entrys_owner_is_the_same_in_the_plan_and_the_publish_in_every_config_mode() {
    use anodizer_core::config::{HomebrewCoreConfig, NpmConfig, PypiConfig};
    let gate = r#"{{ eq .CrateName "app" }}"#.to_string();
    let repo = two_family_repo();
    for mode in SCOPE_MODES {
        let selections: &[&[&str]] = if mode == "single" {
            &[&[], &["app"]]
        } else {
            &[&[], &["app"], &["core"]]
        };
        for selection in selections {
            let mut config = scope_mode_config(mode, |c| {
                c.builds = Some(vec![anodizer_core::config::BuildConfig {
                    binary: Some(c.name.clone()),
                    ..Default::default()
                }]);
            });
            config.npms = Some(vec![NpmConfig {
                name: Some("@o/demo".to_string()),
                if_condition: Some(gate.clone()),
                ..Default::default()
            }]);
            config.pypis = Some(vec![PypiConfig {
                name: Some("demo".to_string()),
                if_condition: Some(gate.clone()),
                ..Default::default()
            }]);
            config.homebrew_cores = Some(vec![HomebrewCoreConfig {
                name: Some("demo".to_string()),
                if_condition: Some(gate.clone()),
                ..Default::default()
            }]);
            let options = || ContextOptions {
                selected_crates: selection.iter().map(|s| s.to_string()).collect(),
                ..Default::default()
            };
            let plan = scope_mode_ctx(repo.path(), config.clone(), options());
            let mut publish = scope_mode_ctx(repo.path(), config, options());
            let built: Vec<String> = publish
                .config
                .selected_crates(&publish.options.selected_crates)
                .iter()
                .map(|c| c.name.clone())
                .collect();
            for name in &built {
                for (kind, file) in [
                    (ArtifactKind::Archive, format!("{name}.tar.gz")),
                    (ArtifactKind::Binary, name.clone()),
                ] {
                    publish.artifacts.add(Artifact {
                        kind,
                        path: std::path::PathBuf::from(format!("dist/{file}")),
                        name: file,
                        target: Some("x86_64-unknown-linux-gnu".to_string()),
                        crate_name: name.clone(),
                        metadata: Default::default(),
                        size: None,
                    });
                }
            }
            let app_owns = mode == "single" || *selection == ["app"];
            for publisher in [
                Box::new(crate::npm::NpmPublisher::new()) as Box<dyn Publisher>,
                Box::new(crate::pypi::publisher::PypiPublisher::new()),
                Box::new(crate::homebrew_core::publisher::HomebrewCorePublisher::new()),
            ] {
                let planned = publisher.config_fully_inactive(&plan);
                let published = publisher.config_fully_inactive(&publish);
                let case = format!("{} {mode} --crate {selection:?}", publisher.name());
                assert_eq!(
                    planned, published,
                    "{case}: the plan and the publish disagree"
                );
                assert_eq!(planned, !app_owns, "{case}");
            }
        }
    }
}
