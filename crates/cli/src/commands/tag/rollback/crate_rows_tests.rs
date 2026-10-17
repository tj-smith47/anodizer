//! A rollback of some of the tags a release run cut, in a workspace whose
//! crates tag separately: only those crates' rows are unwound, a record
//! whose rows name no crate is refused, and `--all-tags` takes the run's
//! other tags along.

use super::types::{Mode, RollbackOpts, Scope};
use anodizer_core::config::Config;
use anodizer_core::log::{StageLogger, Verbosity};
use anodizer_core::publish_report::{PublishReport, PublisherOutcome, PublisherResult};
use anodizer_core::test_helpers::tag_families::scope_mode_config;
use anodizer_core::{PublishEvidence, PublisherGroup};
use anodizer_stage_publish::run_summary::{
    DeterminismAllowlist, RunSummary, RunSummaryResult, write_summary_json,
};
use std::path::Path;

const RUN_TAGS: [&str; 2] = ["app-v2.0.0", "core-v1.0.0"];

fn opts(force: bool) -> RollbackOpts {
    RollbackOpts {
        sha: None,
        dry_run: false,
        no_push: true,
        force,
        all_tags: false,
        scope: Scope::All,
        mode: Mode::Revert,
        branch: None,
        verbose: false,
        debug: false,
        quiet: true,
    }
}

fn row(name: &str, crate_name: Option<&str>) -> PublisherResult {
    PublisherResult {
        name: name.to_string(),
        group: PublisherGroup::Manager,
        required: true,
        outcome: PublisherOutcome::Succeeded,
        evidence: Some(PublishEvidence::new(name)),
        entry_skips: Vec::new(),
        crate_name: crate_name.map(str::to_string),
    }
}

/// The run dir `release --workspace` writes for a run that cut both tags:
/// one row per crate, each naming its crate when `with_crates`.
fn write_run(dist: &Path, with_crates: bool) {
    let rows: Vec<PublisherResult> = ["app", "core"]
        .into_iter()
        .map(|c| row(&format!("orphan-{c}"), with_crates.then_some(c)))
        .collect();
    write_run_rows(dist, rows);
}

/// The run dir of a run that cut both tags, holding `rows` as recorded.
fn write_run_rows(dist: &Path, rows: Vec<PublisherResult>) {
    let run_dir = dist.join("run-core-v1.0.0");
    std::fs::create_dir_all(&run_dir).expect("run dir");
    let report = PublishReport {
        results: rows.clone(),
        ..Default::default()
    };
    std::fs::write(
        run_dir.join("report.json"),
        serde_json::to_string_pretty(&report).expect("serialize"),
    )
    .expect("report.json");
    let summary = RunSummary {
        schema_version: RunSummary::CURRENT_SCHEMA_VERSION,
        anodizer_version: "0.0.0-test".to_string(),
        tag: "core-v1.0.0".to_string(),
        tags: RUN_TAGS.iter().map(|t| t.to_string()).collect(),
        submitter_gated: false,
        announce_gated: false,
        publishers_succeeded: 2,
        publishers_failed: 0,
        irreversibly_published: false,
        verify_release: None,
        retry_backoff_secs: 0.0,
        retry_by_scope: vec![],
        results: rows
            .iter()
            .map(|r| RunSummaryResult {
                name: r.name.clone(),
                group: r.group,
                required: r.required,
                status: "succeeded".to_string(),
                evidence: r.evidence.clone(),
                entry_skips: Vec::new(),
                crate_name: r.crate_name.clone(),
            })
            .collect(),
        determinism_allowlist: DeterminismAllowlist::default(),
    };
    write_summary_json(&summary, &run_dir.join("summary.json")).expect("summary.json");
}

fn config(dist: &Path) -> Config {
    let mut config = scope_mode_config("per-crate", |_| {});
    config.dist = dist.to_path_buf();
    config
}

/// The rows the unwind wrote to `rollback.json` (else the recorded
/// `report.json`, when the unwind wrote nothing), as `(name, touched)`.
fn touched_rows(dist: &Path) -> Vec<(String, bool)> {
    let run_dir = dist.join("run-core-v1.0.0");
    let text = std::fs::read_to_string(run_dir.join("rollback.json"))
        .or_else(|_| std::fs::read_to_string(run_dir.join("report.json")))
        .expect("rollback.json");
    let report: PublishReport = serde_json::from_str(&text).expect("parse");
    report
        .results
        .iter()
        .map(|r| (r.name.clone(), r.outcome != PublisherOutcome::Succeeded))
        .collect()
}

/// Each fixture row names a publisher no registry carries, so a row the
/// unwind reaches turns `RollbackFailed` and the unwind refuses to delete
/// the tags; a row it leaves alone stays `Succeeded`.
#[test]
fn a_rollback_of_one_tag_of_a_run_unwinds_only_that_crates_rows_in_both_directions() {
    for (tags, touched) in [
        (
            vec!["core-v1.0.0"],
            vec![("orphan-app", false), ("orphan-core", true)],
        ),
        (
            vec!["app-v2.0.0"],
            vec![("orphan-app", true), ("orphan-core", false)],
        ),
        (
            vec!["core-v1.0.0", "app-v2.0.0"],
            vec![("orphan-app", true), ("orphan-core", true)],
        ),
    ] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dist = tmp.path().join("dist");
        write_run(&dist, true);
        let tags: Vec<String> = tags.iter().map(|t| t.to_string()).collect();
        let (log, capture) = StageLogger::with_capture("test", Verbosity::Normal);
        let err = super::unwind::unwind_published_state(
            tmp.path(),
            &config(&dist),
            &tags,
            &opts(false),
            &log,
        )
        .expect_err("a reached row is left in place");
        let want: Vec<String> = touched
            .iter()
            .filter(|(_, t)| *t)
            .map(|(n, _)| {
                let krate = n.trim_start_matches("orphan-");
                format!("'{n} ({krate})' (publisher not in current registry) for core-v1.0.0")
            })
            .collect();
        assert!(
            format!("{err:#}").contains(&format!("in place: {}.", want.join(", "))),
            "{tags:?}: {err:#}"
        );
        let got = touched_rows(&dist);
        let want: Vec<(String, bool)> = touched.iter().map(|(n, t)| (n.to_string(), *t)).collect();
        assert_eq!(got, want, "{tags:?}");
        let lines: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
        if tags.len() == 1 {
            let krate = if tags[0] == "core-v1.0.0" {
                "core"
            } else {
                "app"
            };
            assert!(
                lines.iter().any(|l| l
                    == &format!("unwinding publishers recorded for crate {krate} in the release run core-v1.0.0")),
                "{lines:?}"
            );
        } else {
            assert!(
                lines
                    .iter()
                    .any(|l| l == "unwinding publishers recorded for core-v1.0.0"),
                "{lines:?}"
            );
        }
    }
}

#[test]
fn a_record_whose_rows_name_no_crate_is_refused_unless_forced() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dist = tmp.path().join("dist");
    write_run(&dist, false);
    let log = StageLogger::new("test", Verbosity::Quiet);
    for tag in RUN_TAGS {
        let kept = RUN_TAGS.iter().find(|t| **t != tag).expect("sibling");
        let err = super::unwind::unwind_published_state(
            tmp.path(),
            &config(&dist),
            &[tag.to_string()],
            &opts(false),
            &log,
        )
        .expect_err("refused");
        assert_eq!(
            format!("{err:#}"),
            format!(
                "refusing to roll back — the release run under {} also cut {kept}, which this \
                 rollback keeps, and its record names no crate for orphan-app, orphan-core, so \
                 one crate's published work cannot be told from another's. Roll back every tag \
                 of that run with `anodizer tag rollback --all-tags`, or keep {kept} and leave \
                 orphan-app, orphan-core in place with `anodizer tag rollback --force`, which \
                 unwinds only the rows that name {own}.",
                dist.join("run-core-v1.0.0").display(),
                own = tag.split("-v").next().expect("crate")
            )
        );
        assert!(
            !dist.join("run-core-v1.0.0").join("rollback.json").exists(),
            "{tag}: a refusal touches no publisher"
        );
        if tag == "core-v1.0.0" {
            let quoted = format!("{err:#}")
                .replace(
                    &dist.join("run-core-v1.0.0").display().to_string(),
                    "/src/proj/dist/run-core-v1.0.0",
                )
                .replace("orphan-app, orphan-core", "artifactory, blob, uploads");
            let page = anodizer_core::test_helpers::docs_pages::read_docs_page(
                "advanced/release-resilience.md",
            );
            assert!(
                page.contains(&format!("       Error {quoted}\n")),
                "the resilience page quotes the refusal:\n{quoted}"
            );
        }
    }

    let (log, capture) = StageLogger::with_capture("test", Verbosity::Normal);
    super::unwind::unwind_published_state(
        tmp.path(),
        &config(&dist),
        &["core-v1.0.0".to_string()],
        &opts(true),
        &log,
    )
    .expect("--force unwinds only the rows it can attribute, and none of these names a crate");
    assert_eq!(
        touched_rows(&dist),
        vec![
            ("orphan-app".to_string(), false),
            ("orphan-core".to_string(), false)
        ],
        "--force leaves every crate-less row in place"
    );
    assert_eq!(
        capture.warn_messages().first(),
        Some(&format!(
            "the release run under {} records orphan-app, orphan-core without the crate each \
             published for, so --force unwinds only the rows that name core and leaves \
             orphan-app, orphan-core in place, whatever crate they published for; check them by \
             hand. `anodizer tag rollback --all-tags` withdraws them and deletes app-v2.0.0 with \
             them: an npm unpublish and a cargo yank cannot be undone, so app-v2.0.0 can then \
             never be released again at that number — --force",
            dist.join("run-core-v1.0.0").display()
        ))
    );
}

/// `--force` on a record where some rows name their crate and some do not
/// unwinds the rolled-back crate's rows alone: the kept tag's rows, its
/// Submitter row included, and every crate-less row stay.
#[test]
fn force_unwinds_only_the_rows_it_can_attribute_to_a_rolled_back_crate() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dist = tmp.path().join("dist");
    let mut app_submitter = row("orphan-app", Some("app"));
    app_submitter.group = PublisherGroup::Submitter;
    write_run_rows(
        &dist,
        vec![
            app_submitter,
            row("orphan-core", Some("core")),
            row("orphan-shared", None),
        ],
    );
    let (log, capture) = StageLogger::with_capture("test", Verbosity::Normal);
    super::unwind::unwind_published_state(
        tmp.path(),
        &config(&dist),
        &["core-v1.0.0".to_string()],
        &opts(true),
        &log,
    )
    .expect_err("core's unregistered row is left in place");
    assert_eq!(
        touched_rows(&dist),
        vec![
            ("orphan-app".to_string(), false),
            ("orphan-core".to_string(), true),
            ("orphan-shared".to_string(), false)
        ]
    );
    assert!(
        capture.warn_messages().iter().any(|w| w.contains(
            "records orphan-shared without the crate each published for, so --force unwinds \
             only the rows that name core and leaves orphan-shared in place"
        )),
        "{:?}",
        capture.warn_messages()
    );
}

#[test]
fn a_record_whose_rows_name_no_crate_is_unwound_whole_when_every_tag_goes() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dist = tmp.path().join("dist");
    write_run(&dist, false);
    let log = StageLogger::new("test", Verbosity::Quiet);
    let tags: Vec<String> = RUN_TAGS.iter().map(|t| t.to_string()).collect();
    super::unwind::unwind_published_state(tmp.path(), &config(&dist), &tags, &opts(false), &log)
        .expect_err("the unregistered rows are left in place");
    assert_eq!(
        touched_rows(&dist),
        vec![
            ("orphan-app".to_string(), true),
            ("orphan-core".to_string(), true)
        ]
    );
}

fn git(dir: &Path, args: &[&str]) {
    let out = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = std::process::Command::new("git");
            cmd.args(args)
                .current_dir(dir)
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@test.com")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@test.com");
            cmd
        },
        "git",
    );
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn all_tags_adds_every_other_tag_the_run_cut_that_still_exists() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let repo = tmp.path();
    git(repo, &["init", "-q"]);
    git(repo, &["commit", "-q", "--allow-empty", "-m", "first"]);
    git(repo, &["tag", "app-v2.0.0"]);
    git(repo, &["commit", "-q", "--allow-empty", "-m", "second"]);
    git(repo, &["tag", "core-v1.0.0"]);
    std::fs::write(
        repo.join(".anodizer.yaml"),
        "project_name: demo\ncrates:\n  - name: core\n    path: .\n    tag_template: \"core-v{{ .Version }}\"\n  - name: app\n    path: .\n    tag_template: \"app-v{{ .Version }}\"\n",
    )
    .expect("config");
    write_run(&repo.join("dist"), true);
    let log = StageLogger::new("test", Verbosity::Quiet);

    for start in RUN_TAGS {
        let mut deletable = vec![start.to_string()];
        super::run::extend_with_run_siblings(repo, &mut deletable, &log).expect("extend");
        let other = RUN_TAGS.iter().find(|t| **t != start).expect("sibling");
        assert_eq!(
            deletable,
            vec![start.to_string(), other.to_string()],
            "{start}"
        );
    }

    git(repo, &["tag", "-d", "app-v2.0.0"]);
    let mut deletable = vec!["core-v1.0.0".to_string()];
    super::run::extend_with_run_siblings(repo, &mut deletable, &log).expect("extend");
    assert_eq!(
        deletable,
        vec!["core-v1.0.0"],
        "a deleted sibling is not added"
    );

    let mut deletable = vec!["v9.9.9".to_string()];
    super::run::extend_with_run_siblings(repo, &mut deletable, &log).expect("extend");
    assert_eq!(deletable, vec!["v9.9.9"], "a tag no run cut adds nothing");
}

/// A Submitter that published for one crate holds that crate's tag alone
/// when the rows name their crate; a record whose rows do not still holds
/// every tag the run cut.
#[test]
fn a_sibling_crates_burned_submitter_does_not_hold_a_tag_when_rows_name_their_crate() {
    let clear2 = |_: &str, _: &str| Ok(false);
    let clear3 = |_: &str, _: &str, _: &str| Ok(false);
    let moderated = |_: &str, _: &str| Ok(None);
    let winget = |_: &super::guard::WingetProbeSpec| Ok(None);
    let probes = super::guard::BurnProbes {
        crates_io: &clear2,
        npm: &clear3,
        pypi: &clear3,
        chocolatey: &moderated,
        winget: &winget,
    };
    for with_crates in [true, false] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dist = tmp.path().join("dist");
        let run_dir = dist.join("run-core-v1.0.0");
        write_run(&dist, with_crates);
        let summary_path = run_dir.join("summary.json");
        let mut summary = anodizer_stage_publish::run_summary::parse_run_summary_lenient(
            &std::fs::read_to_string(&summary_path).expect("summary"),
        )
        .expect("parse");
        summary.irreversibly_published = true;
        summary.results.push(RunSummaryResult {
            name: "cargo".to_string(),
            group: PublisherGroup::Submitter,
            required: true,
            status: "succeeded".to_string(),
            evidence: None,
            entry_skips: Vec::new(),
            crate_name: with_crates.then(|| "app".to_string()),
        });
        write_summary_json(&summary, &summary_path).expect("rewrite");
        let gh = Path::new("gh-never-called");
        let log = StageLogger::new("test", Verbosity::Quiet);
        let core = super::guard::check_not_irreversibly_published(
            tmp.path(),
            gh,
            &["core-v1.0.0".to_string()],
            &config(&dist),
            &probes,
            &log,
        );
        let app = super::guard::check_not_irreversibly_published(
            tmp.path(),
            gh,
            &["app-v2.0.0".to_string()],
            &config(&dist),
            &probes,
            &log,
        )
        .expect_err("app's own burn holds its tag");
        assert!(
            format!("{app:#}").contains(if with_crates {
                "app-v2.0.0: version burned at cargo (app)"
            } else {
                "app-v2.0.0: version burned at cargo"
            }),
            "{with_crates}: {app:#}"
        );
        if with_crates {
            core.expect("a sibling's burn does not hold core-v1.0.0");
        } else {
            core.expect_err("a record without crates holds every tag of the run");
        }
    }
}

#[test]
fn the_run_directory_is_named_without_a_current_directory_component() {
    let cwd = std::path::Path::new("/work/demo");
    let mut config = anodizer_core::config::Config::default();
    for (dist, want) in [
        ("./dist", "/work/demo/dist"),
        ("dist", "/work/demo/dist"),
        ("./out/./dist", "/work/demo/out/dist"),
        ("/abs/dist", "/abs/dist"),
    ] {
        config.dist = std::path::PathBuf::from(dist);
        assert_eq!(
            super::guard::resolve_dist_dir(cwd, &config),
            std::path::PathBuf::from(want),
            "{dist}"
        );
    }
}

/// The partial-rollback transcript on release-resilience.md is what the
/// unwind prints: core's blob, artifactory and uploads rows are rolled back
/// against a loopback store and server, app's rows stay, and every `•` line
/// of the quoted block is a status line the run printed, in order.
#[test]
#[serial_test::serial(aws_env)]
fn the_partial_rollback_transcript_quoted_in_the_resilience_docs_is_what_the_unwind_prints() {
    use anodizer_core::PublishEvidenceExtra;
    use anodizer_core::log::LogLevel;
    use anodizer_core::publish_evidence::{
        ArtifactoryExtra, ArtifactoryTargetSnapshot, BlobExtra, BlobTargetSnapshot,
    };
    use anodizer_core::test_helpers::scripted_responder::{
        ScriptedRoute, spawn_scripted_responder_with,
    };

    let _skip_signature =
        anodizer_core::test_helpers::env::EnvGuard::set("AWS_SKIP_SIGNATURE", "true");
    let _endpoint = anodizer_core::test_helpers::env::EnvGuard::remove("AWS_ENDPOINT");
    let _endpoint_url = anodizer_core::test_helpers::env::EnvGuard::remove("AWS_ENDPOINT_URL");
    const KEYS: [&str; 3] = [
        "releases/core-v1.0.0/core.tar.gz",
        "releases/core-v1.0.0/core.zip",
        "releases/core-v1.0.0/checksums.txt",
    ];
    const DELETED: &str = "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n";
    let delete_result: &'static str = Box::leak(
        {
            let body = format!(
                "<DeleteResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">{}</DeleteResult>",
                KEYS.iter()
                    .map(|k| format!("<Deleted><Key>{k}</Key></Deleted>"))
                    .collect::<String>()
            );
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        }
        .into_boxed_str(),
    );
    let (addr, _requests) = spawn_scripted_responder_with(move |_| {
        let mut routes = vec![ScriptedRoute {
            method: "POST",
            path_pattern: "/my-release-bucket?delete",
            response: delete_result,
            times: None,
        }];
        for path in [
            "/artifactory/core-1.0.0.tar.gz",
            "/artifactory/core-1.0.0.zip",
            "/uploads/core-1.0.0.tar.gz",
            "/uploads/core-1.0.0.zip",
        ] {
            routes.push(ScriptedRoute {
                method: "DELETE",
                path_pattern: path,
                response: DELETED,
                times: None,
            });
        }
        routes
    });

    let blob = |crate_name: &str| {
        let mut evidence = PublishEvidence::new("blob");
        evidence.extra = PublishEvidenceExtra::Blob(BlobExtra {
            blob_targets: KEYS
                .iter()
                .map(|key| BlobTargetSnapshot {
                    provider: "s3".to_string(),
                    bucket: "my-release-bucket".to_string(),
                    key: key.replace("core", crate_name),
                    region: Some("us-east-1".to_string()),
                    endpoint: Some(format!("http://{addr}")),
                    endpoint_carries_secret: false,
                    overwrote: false,
                })
                .collect(),
        });
        evidence
    };
    let http = |publisher: &str, crate_name: &str| {
        let urls: Vec<String> = ["tar.gz", "zip"]
            .iter()
            .map(|ext| format!("http://{addr}/{publisher}/{crate_name}-1.0.0.{ext}"))
            .collect();
        let mut evidence = PublishEvidence::new(publisher);
        evidence.artifact_paths = urls.iter().map(std::path::PathBuf::from).collect();
        evidence.extra = PublishEvidenceExtra::Artifactory(ArtifactoryExtra {
            artifactory_targets: urls
                .iter()
                .map(|url| ArtifactoryTargetSnapshot {
                    entry: "production".to_string(),
                    url: url.clone(),
                    url_carries_secret: false,
                    auth_used: Some(false),
                    ..Default::default()
                })
                .collect(),
        });
        evidence
    };
    let rows: Vec<PublisherResult> = ["app", "core"]
        .into_iter()
        .flat_map(|c| {
            [blob(c), http("artifactory", c), http("uploads", c)]
                .into_iter()
                .map(move |evidence| PublisherResult {
                    name: evidence.publisher.clone(),
                    group: PublisherGroup::Assets,
                    required: false,
                    outcome: PublisherOutcome::Succeeded,
                    evidence: Some(evidence),
                    entry_skips: Vec::new(),
                    crate_name: Some(c.to_string()),
                })
        })
        .collect();

    let tmp = tempfile::tempdir().expect("tempdir");
    let dist = tmp.path().join("dist");
    write_run_rows(&dist, rows);
    // The unwind finds a row's publisher by the blocks the config holds, so
    // the page's config names a blob store, an artifactory and an upload.
    let mut config = config(&dist);
    for crate_cfg in &mut config.crates {
        crate_cfg.blobs = Some(vec![anodizer_core::config::BlobConfig {
            provider: "s3".to_string(),
            bucket: "my-release-bucket".to_string(),
            ..Default::default()
        }]);
    }
    config.artifactories = Some(vec![anodizer_core::config::ArtifactoryConfig {
        name: Some("production".to_string()),
        ..Default::default()
    }]);
    config.uploads = Some(vec![anodizer_core::config::UploadConfig {
        name: Some("production".to_string()),
        ..Default::default()
    }]);
    let (log, capture) = StageLogger::with_capture("test", Verbosity::Normal);
    super::unwind::unwind_published_state(
        tmp.path(),
        &config,
        &["core-v1.0.0".to_string()],
        &opts(false),
        &log,
    )
    .expect("core's rows are rolled back");

    let run_dir = dist.join("run-core-v1.0.0").display().to_string();
    let printed: Vec<String> = capture
        .all_messages()
        .into_iter()
        .filter(|(level, _)| *level == LogLevel::Status)
        .map(|(_, m)| m.replace(&run_dir, "/src/proj/dist/run-core-v1.0.0"))
        .collect();
    let page =
        anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/release-resilience.md");
    let (_, after) = page
        .split_once("$ anodizer tag rollback --no-push          # only core-v1.0.0 at HEAD\n")
        .expect("the page quotes the partial rollback");
    let quoted: Vec<String> = after
        .lines()
        .take_while(|l| !l.starts_with("```"))
        .filter_map(|l| l.trim_start().strip_prefix("• "))
        .map(str::to_string)
        .collect();
    assert_eq!(quoted.len(), 14, "{quoted:#?}");
    assert_eq!(printed, quoted);
    assert_eq!(
        touched_rows(&dist),
        vec![
            ("blob".to_string(), false),
            ("artifactory".to_string(), false),
            ("uploads".to_string(), false),
            ("blob".to_string(), true),
            ("artifactory".to_string(), true),
            ("uploads".to_string(), true),
        ],
        "app's rows stay"
    );
}
