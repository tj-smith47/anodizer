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
        config: None,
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
        entry_owners: Default::default(),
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
                status: match r.outcome {
                    PublisherOutcome::Failed(_) => "failed",
                    _ => "succeeded",
                }
                .to_string(),
                evidence: r.evidence.clone(),
                entry_skips: Vec::new(),
                entry_owners: r.entry_owners.clone(),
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
                let tag = if krate == "app" {
                    "app-v2.0.0"
                } else {
                    "core-v1.0.0"
                };
                format!("'{n} ({krate})' (publisher not in current registry) for {tag}")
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
        super::run::extend_with_run_siblings(
            repo,
            &mut deletable,
            &super::registry_probe::RunSummaries::default(),
            &log,
        )
        .expect("extend");
        let other = RUN_TAGS.iter().find(|t| **t != start).expect("sibling");
        assert_eq!(
            deletable,
            vec![start.to_string(), other.to_string()],
            "{start}"
        );
    }

    git(repo, &["tag", "-d", "app-v2.0.0"]);
    let mut deletable = vec!["core-v1.0.0".to_string()];
    super::run::extend_with_run_siblings(
        repo,
        &mut deletable,
        &super::registry_probe::RunSummaries::default(),
        &log,
    )
    .expect("extend");
    assert_eq!(
        deletable,
        vec!["core-v1.0.0"],
        "a deleted sibling is not added"
    );

    let mut deletable = vec!["v9.9.9".to_string()];
    super::run::extend_with_run_siblings(
        repo,
        &mut deletable,
        &super::registry_probe::RunSummaries::default(),
        &log,
    )
    .expect("extend");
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
            entry_owners: Default::default(),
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
            &super::registry_probe::RunSummaries::default(),
            &log,
        );
        let app = super::guard::check_not_irreversibly_published(
            tmp.path(),
            gh,
            &["app-v2.0.0".to_string()],
            &config(&dist),
            &probes,
            &super::registry_probe::RunSummaries::default(),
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

/// The npm burn probe asks about the version of the crate that owns the
/// entry. `core` builds only a bare binary, so `app`, whose archives the
/// entry packs, published `demo-cli@2.0.0`: with no run record the probe
/// asks about every crate the config could make the owner (`app` alone),
/// and with one it asks about the recorded owner's version.
#[test]
fn the_npm_burn_probe_asks_about_the_version_of_the_crate_that_owns_the_entry() {
    let yaml = "project_name: demo\ncrates:\n  - name: core\n    path: .\n    tag_template: \"core-v{{ .Version }}\"\n    builds:\n      - binary: core\n    archives:\n      - formats: [binary]\n  - name: app\n    path: .\n    tag_template: \"app-v{{ .Version }}\"\n    builds:\n      - binary: app\nnpms:\n  - name: demo-cli\n";
    for record in [None, Some("app"), Some("core")] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dist = tmp.path().join("dist");
        if let Some(owner) = record {
            let mut npm = row("npm", Some(owner));
            npm.group = PublisherGroup::Submitter;
            npm.outcome = PublisherOutcome::Failed("read timed out after the upload".into());
            npm.entry_owners = [("npms[0]".to_string(), owner.to_string())].into();
            write_run_rows(&dist, vec![npm]);
        }
        let mut config: Config = serde_yaml_ng::from_str(yaml).expect("config");
        config.dist = dist.clone();
        let asked = std::sync::Mutex::new(Vec::new());
        let npm = |_: &str, package: &str, version: &str| {
            asked
                .lock()
                .expect("lock")
                .push(format!("{package}@{version}"));
            Ok(version == "2.0.0")
        };
        let clear2 = |_: &str, _: &str| Ok(false);
        let clear3 = |_: &str, _: &str, _: &str| Ok(false);
        let moderated = |_: &str, _: &str| Ok(None);
        let winget = |_: &super::guard::WingetProbeSpec| Ok(None);
        let probes = super::guard::BurnProbes {
            crates_io: &clear2,
            npm: &npm,
            pypi: &clear3,
            chocolatey: &moderated,
            winget: &winget,
        };
        let tags: Vec<String> = RUN_TAGS.iter().map(|t| t.to_string()).collect();
        let outcome = super::guard::check_not_irreversibly_published(
            tmp.path(),
            Path::new("gh-never-called"),
            &tags,
            &config,
            &probes,
            &super::registry_probe::RunSummaries::default(),
            &StageLogger::new("test", Verbosity::Quiet),
        );
        let asked = asked.into_inner().expect("lock");
        if record == Some("core") {
            assert_eq!(asked, ["demo-cli@1.0.0"]);
            outcome.expect("the recorded owner's version is not published");
        } else {
            assert_eq!(asked, ["demo-cli@2.0.0"], "{record:?}");
            let err = outcome.expect_err("app's published 2.0.0 holds the rollback");
            assert!(
                format!("{err:#}").contains("app-v2.0.0: npm 'demo-cli@2.0.0'"),
                "{record:?}: {err:#}"
            );
        }
    }
}

/// Every row the unwind names (left in place and absence unproven alike) is
/// named by the tag its own crate released, in every config mode: a
/// per-crate run that cut `core-v1.0.0` and `app-v2.0.0` names an `app` row
/// `for app-v2.0.0`; a single-crate or lockstep run, a row with no crate and
/// a crate no rolled-back tag versions keep the run's tag.
#[test]
fn every_unwind_row_is_named_by_the_tag_its_own_crate_released_in_every_config_mode() {
    use anodizer_stage_publish::rollback::PassRow;
    let row = |krate: Option<&str>| PassRow {
        text: "'npm' (absence unproven)".to_string(),
        crate_name: krate.map(str::to_string),
    };
    let tags = |list: &[&str]| list.iter().map(|t| t.to_string()).collect::<Vec<_>>();
    for (mode, rolled_back, run_tag, krate, want) in [
        (
            "per-crate",
            tags(&["core-v1.0.0", "app-v2.0.0"]),
            "core-v1.0.0",
            Some("app"),
            "app-v2.0.0",
        ),
        (
            "per-crate",
            tags(&["core-v1.0.0", "app-v2.0.0"]),
            "core-v1.0.0",
            Some("core"),
            "core-v1.0.0",
        ),
        (
            "per-crate",
            tags(&["app-v2.0.0"]),
            "core-v1.0.0",
            Some("app"),
            "app-v2.0.0",
        ),
        (
            "per-crate",
            tags(&["core-v1.0.0"]),
            "core-v1.0.0",
            Some("app"),
            "core-v1.0.0",
        ),
        (
            "per-crate",
            tags(&["core-v1.0.0", "app-v2.0.0"]),
            "core-v1.0.0",
            None,
            "core-v1.0.0",
        ),
        (
            "lockstep",
            tags(&["v1.0.0"]),
            "v1.0.0",
            Some("app"),
            "v1.0.0",
        ),
        ("lockstep", tags(&["v1.0.0"]), "v1.0.0", None, "v1.0.0"),
        ("single", tags(&["v1.0.0"]), "v1.0.0", Some("app"), "v1.0.0"),
    ] {
        let config = scope_mode_config(mode, |_| {});
        assert_eq!(
            super::unwind::row_tag(&config, &rolled_back, run_tag, &row(krate)),
            want,
            "{mode} {rolled_back:?} {krate:?}"
        );
    }
}
