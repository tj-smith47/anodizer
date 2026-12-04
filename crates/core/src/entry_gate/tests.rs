use super::*;
use crate::config::StringOrBool;
use crate::context::ContextOptions;
use crate::test_helpers::tag_families::{
    SCOPE_MODES, scope_mode_config, scope_mode_ctx, two_family_repo,
};

#[test]
fn each_verdict_names_its_gate_in_one_skip_line() {
    assert_eq!(
        GateVerdict::IfFalsy.skip_line("artifactory entry 'art'", Some("core")),
        "skipped artifactory entry 'art' for crate 'core' — `if` condition evaluated falsy"
    );
    assert_eq!(
        GateVerdict::Skip.skip_line("cloudsmith entry", None),
        "skipped cloudsmith entry — `skip` condition evaluated truthy"
    );
    assert_eq!(
        GateVerdict::SkipUpload.skip_line("cask 'app'", None),
        "skipped cask 'app' upload — skip_upload is set"
    );
}

#[test]
fn the_gates_are_read_skip_then_skip_upload_then_if() {
    let repo = two_family_repo();
    let ctx = scope_mode_ctx(
        repo.path(),
        scope_mode_config("single", |_| {}),
        ContextOptions::default(),
    );
    let yes = StringOrBool::Bool(true);
    assert_eq!(
        entry_gate(&ctx, None, Some(&yes), Some(&yes), Some("false"), None).unwrap(),
        GateVerdict::Skip
    );
    assert_eq!(
        entry_gate(&ctx, None, None, Some(&yes), Some("false"), None).unwrap(),
        GateVerdict::SkipUpload
    );
    assert_eq!(
        entry_gate(&ctx, None, None, None, Some("false"), None).unwrap(),
        GateVerdict::IfFalsy
    );
    assert_eq!(
        entry_gate(&ctx, None, None, None, Some(""), None).unwrap(),
        GateVerdict::Active
    );
}

/// A top-level entry selecting both crates with `if` on app's version:
/// per crate it runs for `app` (2.0.0) and is gated off for `core`
/// (1.0.0); in single-crate and lockstep modes both crates are 1.0.0 and
/// one run-scope verdict turns it off.
#[test]
fn a_top_level_entry_is_read_under_each_crate_it_selects_in_every_config_mode() {
    let ids = ["app".to_string(), "core".to_string()];
    let gate = r#"{{ eq .Version "2.0.0" }}"#;
    for mode in SCOPE_MODES {
        let repo = two_family_repo();
        let ctx = scope_mode_ctx(
            repo.path(),
            scope_mode_config(mode, |_| {}),
            ContextOptions::default(),
        );
        let read = top_level_entry_gate(&ctx, Some(&ids), None, None, Some(gate), None).unwrap();
        let lines = read.skip_lines(&ctx, "artifactory entry 'art'", Some(&ids));
        if mode == "per-crate" {
            assert_eq!(read.runs_for(), Some(vec!["app"]), "{mode}");
            assert!(
                read.admits(&ctx, "app") && !read.admits(&ctx, "core"),
                "{mode}"
            );
            assert_eq!(
                lines,
                vec![
                    "skipped artifactory entry 'art' for crate 'core' — `if` condition evaluated falsy"
                ],
                "{mode}"
            );
        } else {
            assert_eq!(read, EntryGate::Run(GateVerdict::IfFalsy), "{mode}");
            assert!(
                !read.admits(&ctx, "app") && !read.admits(&ctx, "core"),
                "{mode}"
            );
            assert_eq!(
                lines,
                vec!["skipped artifactory entry 'art' — `if` condition evaluated falsy"],
                "{mode}"
            );
        }
        assert_eq!(
            top_level_entry_inactive(&ctx, Some(&ids), None, None, Some(gate)),
            !read.is_active(),
            "{mode}: the plan reader and the publish reader agree"
        );
    }
}

/// Inside a publish pass whose crate the entry's `ids:` do not select, the
/// entry is inactive for the pass and the line names the ids.
#[test]
fn a_pass_whose_crate_the_ids_do_not_select_names_the_ids_in_its_skip_line() {
    let repo = two_family_repo();
    let mut ctx = scope_mode_ctx(
        repo.path(),
        scope_mode_config("per-crate", |_| {}),
        ContextOptions::default(),
    );
    ctx.publish_pass = Some(crate::crate_scope::PublishPass {
        crate_name: "core".to_string(),
        run_selection: Vec::new(),
        run_artifacts: Vec::new(),
    });
    let ids = ["app".to_string()];
    let read = top_level_entry_gate(&ctx, Some(&ids), None, None, None, None).unwrap();
    assert_eq!(read, EntryGate::Crates(Vec::new()));
    assert!(!read.is_active());
    assert_eq!(
        read.skip_lines(&ctx, "uploads entry 'up'", Some(&ids)),
        vec![
            "skipped uploads entry 'up' for crate 'core' — its ids [app] select none of the crate's artifacts"
        ]
    );
    let all = top_level_entry_gate(&ctx, None, None, None, None, None).unwrap();
    assert_eq!(
        all,
        EntryGate::Crates(vec![("core".to_string(), GateVerdict::Active)])
    );
}

/// Outside a publish pass an entry whose `ids:` select no crate of the run
/// (`--crate core` beside `ids: [app]`) runs for none, whatever its gate
/// reads under the selected crate, and the plan reader agrees.
#[test]
fn a_run_whose_crates_the_ids_do_not_select_reads_the_entry_inactive() {
    let repo = two_family_repo();
    let ctx = scope_mode_ctx(
        repo.path(),
        scope_mode_config("per-crate", |_| {}),
        ContextOptions {
            selected_crates: vec!["core".to_string()],
            ..ContextOptions::default()
        },
    );
    let ids = ["app".to_string()];
    let gate = r#"{{ eq .Version "1.0.0" }}"#;
    let read = top_level_entry_gate(&ctx, Some(&ids), None, None, Some(gate), None).unwrap();
    assert_eq!(read, EntryGate::Crates(Vec::new()));
    assert_eq!(
        read.skip_lines(&ctx, "artifactory entry 'art2'", Some(&ids)),
        vec![
            "skipped artifactory entry 'art2' for crate 'core' — its ids [app] select none of the crate's artifacts"
        ]
    );
    assert!(top_level_entry_inactive(
        &ctx,
        Some(&ids),
        None,
        None,
        Some(gate)
    ));
    let both = ["app".to_string(), "core".to_string()];
    let read = top_level_entry_gate(&ctx, Some(&both), None, None, Some(gate), None).unwrap();
    assert_eq!(
        read,
        EntryGate::Crates(vec![("core".to_string(), GateVerdict::Active)])
    );
}

/// A build-stage entry reads the version of the artifact's crate per crate,
/// and the run's version otherwise; `CrateName` names the artifact's crate in
/// every mode.
#[test]
fn an_artifact_gate_reads_the_artifacts_crate_in_every_config_mode() {
    let gate = r#"{{ eq .Version "2.0.0" }}"#;
    let name_gate = r#"{{ eq .CrateName "app" }}"#;
    for mode in SCOPE_MODES {
        let repo = two_family_repo();
        let ctx = scope_mode_ctx(
            repo.path(),
            scope_mode_config(mode, |_| {}),
            ContextOptions::default(),
        );
        let app = artifact_gate(&ctx, "app", None, Some(gate)).unwrap();
        let core = artifact_gate(&ctx, "core", None, Some(gate)).unwrap();
        assert_eq!(
            (
                artifact_gate(&ctx, "app", None, Some(name_gate)).unwrap(),
                artifact_gate(&ctx, "core", None, Some(name_gate)).unwrap(),
            ),
            (GateVerdict::Active, GateVerdict::IfFalsy),
            "{mode}: CrateName"
        );
        if mode == "per-crate" {
            assert_eq!(
                (app, core),
                (GateVerdict::Active, GateVerdict::IfFalsy),
                "{mode}"
            );
        } else {
            assert_eq!(
                (app, core),
                (GateVerdict::IfFalsy, GateVerdict::IfFalsy),
                "{mode}"
            );
        }
    }
}

#[test]
fn an_artifact_of_a_crate_outside_the_run_selection_is_not_admitted() {
    let ids = ["app".to_string(), "core".to_string()];
    let repo = two_family_repo();
    let ctx = scope_mode_ctx(
        repo.path(),
        scope_mode_config("per-crate", |_| {}),
        ContextOptions {
            selected_crates: vec!["app".to_string()],
            ..Default::default()
        },
    );
    let read = top_level_entry_gate(&ctx, Some(&ids), None, None, None, None).unwrap();
    assert_eq!(read.runs_for(), Some(vec!["app"]));
    assert!(read.admits(&ctx, "app"), "the selected crate");
    assert!(
        !read.admits(&ctx, "core"),
        "a configured crate outside the selection"
    );
    assert!(
        read.admits(&ctx, "stranger"),
        "an artifact no configured crate owns"
    );
}

/// Every body of a build or post-publish stage crate that reads a gate
/// itself, through a primitive rather than [`artifact_gate`] /
/// [`artifact_flag`] / [`artifact_gate_with`], with the scope it reads the
/// gate in. A body reading a gate in the run's scope while the crates tag
/// separately reads `core`'s version against `app`'s artifact.
const GATE_SITES: &[(&str, &str, &str)] = &[
    ("stage-announce/src/helpers.rs", "is_enabled", CRATE_SCOPE),
    ("stage-announce/src/lib.rs", "env_requirements", CRATE_SCOPE),
    ("stage-appbundle/src/lib.rs", "run", CRATE_SCOPE),
    ("stage-attest/src/lib.rs", "run", RUN_SCOPE_UNLESS_PER_CRATE),
    (
        "stage-attest/src/lib.rs",
        "off_for",
        RUN_SCOPE_UNLESS_PER_CRATE,
    ),
    (
        "stage-appimage/src/lib.rs",
        "collect_config_jobs",
        RUN_SCOPE_UNLESS_PER_CRATE,
    ),
    ("stage-appimage/src/lib.rs", "env_requirements", REQUIREMENT),
    ("stage-archive/src/plan.rs", "plan_crate", CRATE_SCOPE),
    (
        "stage-blob/src/preflight.rs",
        "config_inactive",
        CRATE_SCOPE,
    ),
    ("stage-blob/src/run.rs", "run_report", CRATE_SCOPE),
    ("stage-build/src/run.rs", "plan_build_jobs", NOT_A_GATE),
    (
        "stage-changelog/src/run.rs",
        "run",
        RUN_SCOPE_UNLESS_PER_CRATE,
    ),
    (
        "stage-checksum/src/run.rs",
        "load_global_defaults",
        RUN_SCOPE_UNLESS_PER_CRATE,
    ),
    ("stage-checksum/src/run.rs", "skipped_by", CRATE_SCOPE),
    ("stage-dmg/src/lib.rs", "run", CRATE_SCOPE),
    (
        "stage-docker/src/command.rs",
        "is_docker_v2_sbom_enabled",
        CRATE_SCOPE,
    ),
    (
        "stage-docker/src/command.rs",
        "is_docker_v2_skipped",
        CRATE_SCOPE,
    ),
    (
        "stage-docker/src/command.rs",
        "resolve_digest_config",
        CRATE_SCOPE,
    ),
    ("stage-docker/src/lib.rs", "env_requirements", REQUIREMENT),
    (
        "stage-docker/src/run/labels.rs",
        "oci_labels_enabled",
        CRATE_SCOPE,
    ),
    (
        "stage-flatpak/src/helpers.rs",
        "any_flatpak_enabled",
        CRATE_SCOPE,
    ),
    (
        "stage-flatpak/src/stage.rs",
        "process_flatpak_cfg",
        CRATE_SCOPE,
    ),
    ("stage-install-script/src/lib.rs", "run", OWNER_SCOPE),
    (
        "stage-makeself/src/lib.rs",
        "collect_makeself_config_jobs",
        RUN_SCOPE_UNLESS_PER_CRATE,
    ),
    ("stage-makeself/src/lib.rs", "env_requirements", REQUIREMENT),
    (
        "stage-msi/src/build.rs",
        "should_skip_msi_config",
        CRATE_SCOPE,
    ),
    (
        "stage-nfpm/src/run/eligibility.rs",
        "nfpm_config_if_proceeds",
        CRATE_SCOPE,
    ),
    (
        "stage-nfpm/src/run/eligibility.rs",
        "should_skip_nfpm_config",
        CRATE_SCOPE,
    ),
    ("stage-notarize/src/lib.rs", "env_requirements", REQUIREMENT),
    (
        "stage-notarize/src/lib.rs",
        "run",
        RUN_SCOPE_UNLESS_PER_CRATE,
    ),
    (
        "stage-notarize/src/run.rs",
        "block_skip_truthy",
        CRATE_SCOPE,
    ),
    (
        "stage-notarize/src/run.rs",
        "run_cross_platform",
        RUN_SCOPE_UNLESS_PER_CRATE,
    ),
    (
        "stage-notarize/src/run.rs",
        "run_native",
        RUN_SCOPE_UNLESS_PER_CRATE,
    ),
    ("stage-nsis/src/lib.rs", "run", CRATE_SCOPE),
    ("stage-pkg/src/stage.rs", "run", CRATE_SCOPE),
    ("stage-sbom/src/stage.rs", "env_requirements", REQUIREMENT),
    (
        "stage-sign/src/helpers.rs",
        "if_gate_admits_config",
        RUN_SCOPE_UNLESS_PER_CRATE,
    ),
    (
        "stage-sign/src/lib.rs",
        "docker_sign_env_requirements",
        REQUIREMENT,
    ),
    ("stage-sign/src/lib.rs", "run", NOT_A_GATE),
    (
        "stage-sign/src/process/authenticode.rs",
        "process_authenticode_config",
        NOT_A_GATE,
    ),
    (
        "stage-sign/src/process/sign_configs.rs",
        "process_sign_configs",
        NOT_A_GATE,
    ),
    (
        "stage-snapcraft/src/gate.rs",
        "snap_cfg_skipped",
        CRATE_SCOPE,
    ),
    (
        "stage-snapcraft/src/promote.rs",
        "resolve_snap_names",
        ROOT_COMMAND,
    ),
    (
        "stage-snapcraft/src/publish_stage/revision.rs",
        "render_skip_decisions",
        CRATE_SCOPE,
    ),
    (
        "stage-snapcraft/src/targets.rs",
        "collect_snapcraft_targets",
        CRATE_SCOPE,
    ),
    ("stage-srpm/src/lib.rs", "run", OWNER_SCOPE),
    ("stage-upx/src/lib.rs", "required_upx_tools", REQUIREMENT),
    ("stage-upx/src/lib.rs", "run", RUN_SCOPE_UNLESS_PER_CRATE),
];

const CRATE_SCOPE: &str = "read inside the crate's own scope (own_crate_scope, with_own_crate_scope, \
     crate_scoped_vars, a per-crate publish pass or release loop)";
const OWNER_SCOPE: &str = "a repository-level stage read in the release owner's scope";
const RUN_SCOPE_UNLESS_PER_CRATE: &str = "read once in the run's scope when one version holds or the \
     gate is literal; a templated gate of separately tagged crates goes through artifact_gate per artifact";
const REQUIREMENT: &str = "a requirement reader: a templated gate of separately tagged crates counts as \
     active, so the requirement over-collects instead of reading the root's version";
const NOT_A_GATE: &str = "an `output:` or `no_unique_dist_dir` flag, which selects no artifact";
const ROOT_COMMAND: &str =
    "the promote command, which runs outside a release and has no crate scope";

const GATE_PRIMITIVES: &[&str] = &[
    "evaluate_if_condition(",
    "try_evaluates_to_true(",
    "evaluates_to_true(",
    "skip_with_log(",
    "crate_entry_runs(",
];

fn body_fn_name(body: &str) -> String {
    let at = body.find("fn ").map_or(0, |i| i + 3);
    body[at..]
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect()
}

/// A `.should_skip(` on a config, not the run's `--skip` set (`ctx.should_skip(STAGE)`).
fn calls_a_config_should_skip(body: &str) -> bool {
    body.match_indices(".should_skip(")
        .any(|(i, _)| !body[..i].ends_with("ctx"))
}

fn direct_gate_readers() -> Vec<(String, String)> {
    let mut found = Vec::new();
    for source in crate::test_helpers::test_sources::production_corpus() {
        let path = source.path.to_string_lossy().replace('\\', "/");
        let Some(rel) = path.split("crates/").nth(1) else {
            continue;
        };
        if !rel.starts_with("stage-") || rel.starts_with("stage-publish/") {
            continue;
        }
        for body in &source.bodies {
            if GATE_PRIMITIVES.iter().any(|p| body.contains(p)) || calls_a_config_should_skip(body)
            {
                found.push((rel.to_string(), body_fn_name(body)));
            }
        }
    }
    found.sort();
    found.dedup();
    found
}

#[test]
fn every_direct_gate_reader_of_a_stage_names_the_scope_it_reads_in() {
    let found = direct_gate_readers();
    assert!(
        found.len() >= 40,
        "the scan found {} readers; it stopped reading",
        found.len()
    );
    let listed: Vec<(String, String)> = GATE_SITES
        .iter()
        .map(|(p, f, _)| (p.to_string(), f.to_string()))
        .collect();
    let unlisted: Vec<_> = found.iter().filter(|s| !listed.contains(s)).collect();
    let stale: Vec<_> = listed.iter().filter(|s| !found.contains(s)).collect();
    assert!(
        unlisted.is_empty() && stale.is_empty(),
        "these stage bodies read a gate through a primitive and are not in GATE_SITES \
         (route the gate through artifact_gate / artifact_flag, or list the body with the \
         scope it reads in): {unlisted:#?}\nthese GATE_SITES entries match no body: {stale:#?}"
    );
}

#[test]
fn the_gate_site_scan_tells_a_config_gate_from_the_runs_skip_set() {
    assert!(calls_a_config_should_skip(
        "fn f() { if cfg.should_skip(render)? {} }"
    ));
    assert!(!calls_a_config_should_skip(
        "fn f() { if ctx.should_skip(STAGE) {} }"
    ));
    assert!(!calls_a_config_should_skip(
        r#"fn f() { if ctx.should_skip("sign") {} }"#
    ));
    assert_eq!(
        body_fn_name("pub(crate) fn plan_crate(ctx: &Context) {}"),
        "plan_crate"
    );
}

#[test]
fn partition_by_crate_asks_each_crate_once_and_names_each_left_out_crate_once() {
    let items = vec![("app", 1), ("core", 2), ("app", 3), ("cli", 4), ("core", 5)];
    let mut asked: Vec<String> = Vec::new();
    let (kept, left_out) = partition_by_crate(
        items,
        |i| i.0,
        |krate| {
            asked.push(krate.to_string());
            Ok(krate == "app")
        },
    )
    .unwrap();
    assert_eq!(kept, vec![("app", 1), ("app", 3)]);
    assert_eq!(left_out, vec!["core".to_string(), "cli".to_string()]);
    assert_eq!(asked, vec!["app", "core", "cli"]);
    let err = partition_by_crate(vec![("app", 1)], |i| i.0, |_| anyhow::bail!("boom")).unwrap_err();
    assert_eq!(format!("{err:#}"), "boom");
}

/// A per-crate workspace whose `app` has no release tag (its template
/// matches none of the repository's tags), with its log captured.
fn untagged_app_ctx() -> (tempfile::TempDir, Context, crate::log::LogCapture) {
    let repo = two_family_repo();
    let config = scope_mode_config("per-crate", |c| {
        if c.name == "app" {
            c.tag_template = Some("never-v{{ .Version }}".to_string());
        }
    });
    let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
    let capture = crate::log::LogCapture::new();
    ctx.with_log_capture(capture.clone());
    (repo, ctx, capture)
}

fn untagged_warnings(capture: &crate::log::LogCapture) -> Vec<String> {
    capture
        .warn_messages()
        .into_iter()
        .filter(|m| m.contains("no release tag"))
        .collect()
}

/// On a crate with no release tag the literal gates are read first: a
/// templated `if` beside `skip: true` does not turn the literal off, and no
/// warning is given since the template decides nothing.
#[test]
fn a_literal_skip_on_an_untagged_crate_is_honoured_beside_a_templated_gate() {
    let (_repo, ctx, capture) = untagged_app_ctx();
    let gate = r#"{{ eq .Version "9.9.9" }}"#;
    let yes = StringOrBool::Bool(true);
    assert_eq!(
        entry_gate(&ctx, Some("app"), Some(&yes), None, Some(gate), None).unwrap(),
        GateVerdict::Skip
    );
    let literal_upload = StringOrBool::String("true".to_string());
    assert_eq!(
        entry_gate(
            &ctx,
            Some("app"),
            None,
            Some(&literal_upload),
            Some(gate),
            None
        )
        .unwrap(),
        GateVerdict::SkipUpload
    );
    assert_eq!(
        entry_gate(
            &ctx,
            Some("app"),
            Some(&StringOrBool::String(gate.to_string())),
            None,
            Some("false"),
            None
        )
        .unwrap(),
        GateVerdict::IfFalsy
    );
    assert!(untagged_warnings(&capture).is_empty());
}

/// `skip: false` beside a templated `if` on a crate with no release tag
/// leaves the entry on, with the one warning naming the crate.
#[test]
fn a_templated_gate_on_an_untagged_crate_reads_active_with_its_warning() {
    let (_repo, ctx, capture) = untagged_app_ctx();
    let no = StringOrBool::Bool(false);
    for _ in 0..2 {
        assert_eq!(
            entry_gate(
                &ctx,
                Some("app"),
                Some(&no),
                None,
                Some(r#"{{ eq .Version "9.9.9" }}"#),
                None
            )
            .unwrap(),
            GateVerdict::Active
        );
    }
    assert_eq!(
        untagged_warnings(&capture),
        vec![untagged_gate_warning("app")]
    );
    let auto = StringOrBool::String("auto".to_string());
    assert_eq!(
        entry_gate(&ctx, Some("app"), None, Some(&auto), None, None).unwrap(),
        GateVerdict::Active,
        "skip_upload: auto reads the prerelease, which the untagged crate does not have"
    );
}

/// [`artifact_flag`] reads a literal flag on an untagged crate as written:
/// only a templated flag takes the untagged answer.
#[test]
fn a_literal_flag_on_an_untagged_crate_is_read_as_written() {
    let (_repo, ctx, capture) = untagged_app_ctx();
    assert!(!artifact_flag(&ctx, "app", &StringOrBool::Bool(false)).unwrap());
    assert!(untagged_warnings(&capture).is_empty());
    assert!(
        artifact_flag(
            &ctx,
            "app",
            &StringOrBool::String(r#"{{ eq .Version "9.9.9" }}"#.to_string())
        )
        .unwrap()
    );
    assert_eq!(
        untagged_warnings(&capture),
        vec![untagged_gate_warning("app")]
    );
}

/// A gate that names no version variable is evaluated on a crate with no
/// release tag: `CrateName` is the crate's own whatever its tag, and a tag
/// variable's name inside a string literal reads no version.
#[test]
fn a_crate_name_gate_on_an_untagged_crate_is_read_in_its_own_name() {
    let (_repo, ctx, capture) = untagged_app_ctx();
    assert_eq!(
        entry_gate(
            &ctx,
            Some("app"),
            None,
            None,
            Some(r#"{{ eq .CrateName "core" }}"#),
            None
        )
        .unwrap(),
        GateVerdict::IfFalsy
    );
    assert_eq!(
        entry_gate(
            &ctx,
            Some("app"),
            None,
            None,
            Some(r#"{{ eq .CrateName "app" }}"#),
            None
        )
        .unwrap(),
        GateVerdict::Active
    );
    assert_eq!(
        entry_gate(
            &ctx,
            Some("app"),
            None,
            None,
            Some(r#"{{ contains .ProjectName "Version" }}"#),
            None
        )
        .unwrap(),
        GateVerdict::IfFalsy,
        "a tag variable's name inside a string is not a read of the version"
    );
    assert!(untagged_warnings(&capture).is_empty());
}

#[test]
fn a_template_reads_the_version_when_it_names_a_tag_variable() {
    for t in [
        r#"{{ eq .Version "1.0.0" }}"#,
        "{{ .Tag }}",
        "{{ if .Prerelease }}true{{ end }}",
        "{{ .PreviousTag }}",
        "{{ gt .Major 1 }}",
        "{{ Version }}",
        "{{ $.Tag }}",
        "{% if Prerelease %}x{% endif %}",
        r#"{{ eq .Version "Major" }}"#,
        "{{ .ReleaseURL }}",
    ] {
        assert!(template_reads_version(t), "{t}");
    }
    for t in [
        r#"{{ eq .CrateName "app" }}"#,
        "{{ .Env.VERSION_PIN }}",
        r#"{{ eq .Env.Version "1" }}"#,
        r#"{{ eq .Var.Tag "x" }}"#,
        r#"{{ contains .ProjectName "Major" }}"#,
        "{{ contains .ProjectName 'Tag' }}",
        "{# .Version #}",
        "{{ (index .Env \"X\").Major }}",
        "{{ IsSnapshot }}",
        "Version",
        "",
    ] {
        assert!(!template_reads_version(t), "{t}");
    }
}

/// A build stage that reads a block's `skip` once per crate prints one line
/// per skipped crate, once however many artifacts of the crate it reaches,
/// and records the skip under its stage for the end-of-pipeline summary.
#[test]
fn a_per_crate_skip_prints_its_line_once_and_is_recorded_for_the_summary() {
    use crate::config::Config;
    use crate::log::{LogLevel, StageLogger, Verbosity};
    let ctx = Context::new(Config::default(), ContextOptions::default());
    let (log, cap) = StageLogger::with_capture("checksum", Verbosity::Normal);
    report_crate_skip(&ctx, &log, "checksum", "checksum", "core");
    report_crate_skip(&ctx, &log, "checksum", "checksum", "core");
    report_crate_skip(
        &ctx,
        &log,
        "notarize",
        &entry_key("notarize.macos", 0),
        "app",
    );
    assert_eq!(
        cap.printed_messages(LogLevel::Status),
        vec![
            "skipped checksum for crate 'core' — `skip` condition evaluated truthy".to_string(),
            "skipped notarize.macos[0] for crate 'app' — `skip` condition evaluated truthy"
                .to_string(),
        ]
    );
    let events: Vec<(String, String, String)> = ctx
        .skip_memento
        .snapshot()
        .into_iter()
        .map(|e| (e.stage, e.label, e.reason))
        .collect();
    let truthy = "`skip` condition evaluated truthy".to_string();
    assert_eq!(
        events,
        vec![
            (
                "checksum".to_string(),
                "checksum for crate 'core'".to_string(),
                truthy.clone()
            ),
            (
                "notarize".to_string(),
                "notarize.macos[0] for crate 'app'".to_string(),
                truthy
            ),
        ]
    );
}

#[test]
fn an_if_that_turns_a_crate_off_is_reported_like_a_skip() {
    use crate::config::Config;
    use crate::log::{LogLevel, StageLogger, Verbosity};
    let ctx = Context::new(Config::default(), ContextOptions::default());
    let (log, cap) = StageLogger::with_capture("dmg", Verbosity::Normal);
    for _ in 0..2 {
        report_crate_gate(
            &ctx,
            &log,
            "dmg",
            &entry_key("dmgs", 1),
            "core",
            GateVerdict::IfFalsy,
        );
    }
    assert_eq!(
        cap.printed_messages(LogLevel::Status),
        vec!["skipped dmgs[1] for crate 'core' — `if` condition evaluated falsy".to_string()]
    );
    let events: Vec<(String, String, String)> = ctx
        .skip_memento
        .snapshot()
        .into_iter()
        .map(|e| (e.stage, e.label, e.reason))
        .collect();
    assert_eq!(
        events,
        vec![(
            "dmg".to_string(),
            "dmgs[1] for crate 'core'".to_string(),
            "`if` condition evaluated falsy".to_string()
        )]
    );
}

#[test]
fn crate_entry_runs_reads_skip_before_if_and_reports_the_first_that_turns_the_entry_off() {
    use crate::config::Config;
    use crate::log::{LogLevel, StageLogger, Verbosity};
    let render = |t: &str| Ok(t.to_string());
    let cases: [(Option<StringOrBool>, Option<&str>, Option<&str>); 4] = [
        (
            Some(StringOrBool::Bool(true)),
            Some("false"),
            Some("skipped dmgs[0] for crate 'core' — `skip` condition evaluated truthy"),
        ),
        (
            Some(StringOrBool::Bool(false)),
            Some("false"),
            Some("skipped dmgs[0] for crate 'core' — `if` condition evaluated falsy"),
        ),
        (
            None,
            Some("false"),
            Some("skipped dmgs[0] for crate 'core' — `if` condition evaluated falsy"),
        ),
        (Some(StringOrBool::Bool(false)), Some("true"), None),
    ];
    for (skip, if_condition, line) in cases {
        let ctx = Context::new(Config::default(), ContextOptions::default());
        let (log, cap) = StageLogger::with_capture("dmg", Verbosity::Normal);
        let runs = crate_entry_runs(
            &ctx,
            &log,
            "dmg",
            &entry_key("dmgs", 0),
            "core",
            skip.as_ref(),
            if_condition,
            render,
        )
        .unwrap();
        assert_eq!(runs, line.is_none(), "skip {skip:?}, if {if_condition:?}");
        let printed = cap.printed_messages(LogLevel::Status);
        assert_eq!(
            printed,
            line.map(str::to_string).into_iter().collect::<Vec<_>>()
        );
        assert_eq!(
            ctx.skip_memento.snapshot().len(),
            usize::from(line.is_some())
        );
    }
}

/// The page each stage's per-crate gate line is quoted on, and the label the
/// line names there. Which verdicts a stage prints is read from its calls
/// ([`reported_crate_gates`]), so a stage that starts reporting an `if` must
/// quote that line too.
const STAGE_GATE_PAGES: &[(&str, &str, &str)] = &[
    ("changelog", "more/changelog.md", "changelog"),
    ("checksum", "packages/checksums.md", "checksum"),
    ("attest", "sign/attestations.md", "attest"),
    ("notarize", "sign/notarize.md", "notarize.macos[<i>]"),
    ("sbom", "packages/source-sbom.md", "sboms[<i>]"),
    ("makeself", "packages/makeself.md", "makeselfs[<i>]"),
    ("appimage", "packages/appimage.md", "appimages[<i>]"),
    ("appbundle", "packages/app-bundles.md", "app_bundles[<i>]"),
    ("blob", "publish/blob-storage.md", "blobs[<i>]"),
    ("dmg", "packages/dmg.md", "dmgs[<i>]"),
    ("pkg", "packages/pkg.md", "pkgs[<i>]"),
    ("msi", "packages/msi.md", "msis[<i>]"),
    ("nsis", "packages/nsis.md", "nsis[<i>]"),
    ("flatpak", "packages/flatpak.md", "flatpaks[<i>]"),
    ("snapcraft", "packages/snapcraft.md", "snapcrafts[<i>]"),
    ("docker", "packages/docker.md", "dockers_v2[<i>]"),
    ("archive", "packages/archives.md", "archives[<i>]"),
    ("nfpm", "packages/nfpm.md", "nfpms[<i>]"),
    ("upx", "builds/upx.md", "upx[<i>]"),
];

/// The top-level arguments of the call whose `(` ends at byte `open` of `text`.
fn call_arguments(text: &str, open: usize) -> Vec<String> {
    let mut args = Vec::new();
    let mut depth = 0usize;
    let mut current = String::new();
    for ch in text[open + 1..].chars() {
        match ch {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' if depth == 0 => break,
            ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => {
                args.push(current.trim().to_string());
                current.clear();
                continue;
            }
            _ => {}
        }
        current.push(ch);
    }
    if !current.trim().is_empty() {
        args.push(current.trim().to_string());
    }
    args
}

/// The verdicts a call of a crate-gate reporter prints, read from its
/// arguments: `report_crate_skip` a skip, `report_crate_gate` the verdict it
/// is handed, `crate_entry_runs` an `if` and, unless its skip is `None`, a
/// skip. `None` when an argument cannot be read.
fn reported_verdicts(callee: &str, args: &[String]) -> Option<Vec<GateVerdict>> {
    match callee {
        "report_crate_skip" => Some(vec![GateVerdict::Skip]),
        "report_crate_gate" => {
            let name = args.get(5)?.rsplit("::").next()?.trim();
            Some(vec![match name {
                "Skip" => GateVerdict::Skip,
                "IfFalsy" => GateVerdict::IfFalsy,
                "Disabled" => GateVerdict::Disabled,
                _ => return None,
            }])
        }
        "crate_entry_runs" => Some(if args.get(5)? == "None" {
            vec![GateVerdict::IfFalsy]
        } else {
            vec![GateVerdict::Skip, GateVerdict::IfFalsy]
        }),
        _ => None,
    }
}

/// Every stage a production body reports a per-crate gate for, with the
/// verdicts its calls print, and each call whose stage or verdict cannot be
/// read. A body that reports a gate and also reads an `if` itself is listed
/// with the unreadable calls: the `if` it reads could be read before the
/// `skip`.
fn reported_crate_gates() -> (
    std::collections::BTreeMap<String, Vec<GateVerdict>>,
    Vec<String>,
) {
    use crate::test_helpers::test_sources::{cached_regex, production_corpus, without_comments};
    let call =
        cached_regex(r"(^|[^A-Za-z0-9_])(report_crate_skip|report_crate_gate|crate_entry_runs)\(");
    let mut stages: std::collections::BTreeMap<String, Vec<GateVerdict>> = Default::default();
    let mut unread = Vec::new();
    for source in production_corpus() {
        let path = source.path.to_string_lossy().replace('\\', "/");
        if path.ends_with("core/src/entry_gate.rs") || path.contains("/test_helpers/") {
            continue;
        }
        for body in &source.bodies {
            let body = without_comments(body);
            let mut reports = false;
            for caps in call.captures_iter(&body) {
                let callee = caps.get(2).unwrap();
                let args = call_arguments(&body, callee.end());
                let stage = args
                    .get(2)
                    .and_then(|s| s.strip_prefix('"')?.strip_suffix('"'));
                match (stage, reported_verdicts(callee.as_str(), &args)) {
                    (Some(stage), Some(verdicts)) => {
                        reports = true;
                        let known = stages.entry(stage.to_string()).or_default();
                        for v in verdicts {
                            if !known.contains(&v) {
                                known.push(v);
                            }
                        }
                    }
                    _ => unread.push(format!("{path}: {}({})", callee.as_str(), args.join(", "))),
                }
            }
            if reports && body.contains("evaluate_if_condition(") {
                unread.push(format!(
                    "{path}: reports a crate gate and reads an `if` itself"
                ));
            }
        }
    }
    (stages, unread)
}

#[test]
fn every_stage_page_quotes_the_per_crate_skip_line_the_stage_prints() {
    let (stages, unread) = reported_crate_gates();
    assert!(
        unread.is_empty(),
        "crate gate calls the scan cannot read: {unread:#?}"
    );
    assert!(stages.len() >= 19, "the scan found only {stages:?}");
    let mut missing = Vec::new();
    for (stage, verdicts) in &stages {
        let Some((_, page, label)) = STAGE_GATE_PAGES.iter().find(|(s, ..)| s == stage) else {
            missing.push(format!(
                "stage '{stage}' reports a crate gate and has no page in STAGE_GATE_PAGES"
            ));
            continue;
        };
        let text = crate::test_helpers::docs_pages::read_docs_page(page);
        for verdict in verdicts {
            let quoted = format!("`` {} ``", verdict.skip_line(label, Some("<crate>")));
            if !text.contains(&quoted) {
                missing.push(format!("{page}: {quoted}"));
            }
        }
    }
    for (stage, page, _) in STAGE_GATE_PAGES {
        if !stages.contains_key(*stage) {
            missing.push(format!(
                "{page}: stage '{stage}' reports no crate gate (stale entry)"
            ));
        }
    }
    let order = crate::test_helpers::docs_pages::read_docs_page("general/templates.md");
    if !order.contains("An entry that sets both `skip:` and `if:` reads `skip:` first.") {
        missing.push("general/templates.md: the skip-before-if order".to_string());
    }
    assert!(
        missing.is_empty(),
        "pages missing the per-crate skip line: {missing:#?}"
    );
}

#[test]
fn the_crate_gate_scan_reads_each_reporter_call() {
    let args = |s: &str| call_arguments(s, s.find('(').unwrap());
    assert_eq!(
        reported_verdicts(
            "crate_entry_runs",
            &args(r#"f(ctx, log, "nfpm", &k(a, b), c, None, x.as_deref(), |t| r(t))"#)
        ),
        Some(vec![GateVerdict::IfFalsy])
    );
    assert_eq!(
        reported_verdicts(
            "crate_entry_runs",
            &args(r#"f(ctx, log, "dmg", &key, c, cfg.skip.as_ref(), i, |t| r(t))"#)
        ),
        Some(vec![GateVerdict::Skip, GateVerdict::IfFalsy])
    );
    assert_eq!(
        reported_verdicts(
            "report_crate_gate",
            &args(r#"f(ctx, &log, "upx", &k("upx", i), c, GateVerdict::Disabled)"#)
        ),
        Some(vec![GateVerdict::Disabled])
    );
    assert_eq!(
        reported_verdicts(
            "report_crate_gate",
            &args(r#"f(ctx, &log, "upx", &k, c, verdict)"#)
        ),
        None
    );
    assert_eq!(
        reported_verdicts(
            "report_crate_skip",
            &args(r#"f(ctx, &log, "attest", "attest", c)"#)
        ),
        Some(vec![GateVerdict::Skip])
    );
}

/// Bodies that spell a per-crate gate line by hand, each with its reason.
const HAND_SPELLED_CRATE_GATE_LINES: &[(&str, &str, &str)] = &[
    (
        "stage-sign/src/process/sign_configs.rs",
        "process_sign_configs",
        "the sign stage records an `if` for the whole config, whose label the \
         verify-release waiver matches; the line per crate is detail at verbose",
    ),
    (
        "stage-sign/src/lib.rs",
        "run",
        "the docker-sign `if` is recorded for the whole config like the sign \
         stage's; the line per crate is detail at verbose",
    ),
];

/// Whether `body` spells a gate line naming a crate by hand: a string
/// literal holding `for crate` beside a gate's reason (`skip=true`,
/// `condition evaluated`) or a `config skipped` / `for crate {} skipped`
/// wording, or a `skip_with_log(` call whose label names a crate.
fn spells_a_crate_gate_line(body: &str) -> bool {
    use crate::test_helpers::test_sources::{cached_regex, literal_spans, without_comments};
    let body = without_comments(body);
    let gate = cached_regex(
        r"config skipped for crate|for crate \S+ skipped|for crate.*(skip=true|condition evaluated)",
    );
    if literal_spans(&body)
        .into_iter()
        .any(|span| gate.is_match(&body[span]))
    {
        return true;
    }
    body.match_indices("skip_with_log(").any(|(i, _)| {
        let rest = &body[i..];
        let end = rest.find(")?").unwrap_or(rest.len());
        rest[..end].contains("for crate")
    })
}

#[test]
fn every_per_crate_gate_line_is_printed_through_report_crate_gate() {
    let mut found = Vec::new();
    for source in crate::test_helpers::test_sources::production_corpus() {
        let path = source.path.to_string_lossy().replace('\\', "/");
        let Some(rel) = path.split("crates/").nth(1) else {
            continue;
        };
        if rel == "core/src/entry_gate.rs" {
            continue;
        }
        for body in &source.bodies {
            if spells_a_crate_gate_line(body) {
                found.push((rel.to_string(), body_fn_name(body)));
            }
        }
    }
    found.sort();
    found.dedup();
    let listed: Vec<(String, String)> = HAND_SPELLED_CRATE_GATE_LINES
        .iter()
        .map(|(p, f, _)| (p.to_string(), f.to_string()))
        .collect();
    let unlisted: Vec<_> = found.iter().filter(|s| !listed.contains(s)).collect();
    let stale: Vec<_> = listed.iter().filter(|s| !found.contains(s)).collect();
    assert!(
        unlisted.is_empty() && stale.is_empty(),
        "these bodies spell a per-crate skip line by hand; print it through \
         entry_gate::report_crate_skip / report_crate_gate (once per run, recorded for \
         the Summary) or list the body with its reason: {unlisted:#?}\n\
         these HAND_SPELLED_CRATE_GATE_LINES entries match no body: {stale:#?}"
    );
}

#[test]
fn the_crate_gate_line_scan_tells_a_hand_spelled_line_from_the_helper() {
    for hand in [
        r#"fn f() { log.status(&format!("dmg config skipped for crate {}", k)); }"#,
        r#"fn f() { log.status(&format!("skipped dockers_v2[{}] for crate {} — skip=true", i, k)); }"#,
        r#"fn f() { log.status(&format!("skipped pkg config '{}' for crate {} — `if` condition evaluated falsy", i, k)); }"#,
        r#"fn f() { log.status(&format!("blob config for crate {} skipped — x", k)); }"#,
        r#"fn f() { if ctx.skip_with_log(&s, &log, &format!("checksum for crate {c}"))? {} }"#,
    ] {
        assert!(spells_a_crate_gate_line(hand), "{hand}");
    }
    for clean in [
        r#"fn f() { report_crate_skip(ctx, log, "dmg", &entry_key("dmgs", i), &k); }"#,
        r#"fn f() { log.status(&format!("skipped flatpak for crate '{}' — no Linux binary", k)); }"#,
        r#"fn f() { // dmg config skipped for crate x
        }"#,
        r#"fn f() { if ctx.skip_with_log(&s, &log, "checksum globally")? {} }"#,
        r#"fn f() { Some(format!("release skipped for crate '{c}'")) }"#,
    ] {
        assert!(!spells_a_crate_gate_line(clean), "{clean}");
    }
}

/// Whether a name or an expression formatted into a label names an entry's
/// `id:` instead of its index.
fn names_an_id(expr: &str) -> bool {
    let expr = expr.trim().trim_start_matches('&');
    expr == "id"
        || expr == "id_label"
        || expr.ends_with("_id")
        || expr.ends_with(".id")
        || expr.contains("resolved_id()")
        || expr.contains(".id.as_deref()")
}

/// The labels in `body` that name a config entry by its `id:` (`sbom[{id}]`,
/// `upx[{}]` handed an id, `archives[default]`) where the label convention
/// is the entry's key and index (`sboms[0]`, [`entry_key`]).
fn id_keyed_labels(body: &str) -> Vec<String> {
    use crate::test_helpers::test_sources::{cached_regex, literal_spans, without_comments};
    let body = without_comments(body);
    let named = cached_regex(r"[A-Za-z_]\[\{([A-Za-z_][A-Za-z0-9_.]*)\}\]");
    let default = cached_regex(r"[a-z_]\[default\]");
    let placeholder = cached_regex(r"\{([^{}]*)\}");
    let mut found = Vec::new();
    for span in literal_spans(&body) {
        let end = span.end;
        let lit = &body[span];
        for caps in named.captures_iter(lit) {
            if names_an_id(&caps[1]) {
                found.push(lit.to_string());
            }
        }
        if default.is_match(lit) {
            found.push(lit.to_string());
        }
        let text = lit.replace("{{", "  ").replace("}}", "  ");
        let mut positional = 0usize;
        let mut id_slots = Vec::new();
        for m in placeholder.captures_iter(&text) {
            let inner = &m[1];
            if !(inner.is_empty() || inner.starts_with(':')) {
                continue;
            }
            let whole = m.get(0).unwrap();
            let bracketed = text[..whole.start()].ends_with('[')
                && text[whole.end()..].starts_with(']')
                && text[..whole.start() - 1]
                    .chars()
                    .last()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
            if bracketed {
                id_slots.push(positional);
            }
            positional += 1;
        }
        if id_slots.is_empty() {
            continue;
        }
        let rest = &body[end..];
        let Some(comma) = rest.find(|c: char| !c.is_whitespace()) else {
            continue;
        };
        if !rest[comma..].starts_with(',') {
            continue;
        }
        let args = call_arguments(rest, comma);
        for slot in id_slots {
            if args.get(slot).is_some_and(|a| names_an_id(a)) {
                found.push(lit.to_string());
            }
        }
    }
    found
}

#[test]
fn no_production_label_names_an_entry_by_its_id() {
    let mut found = Vec::new();
    let mut read = 0usize;
    for source in crate::test_helpers::test_sources::production_corpus() {
        let path = source.path.to_string_lossy().replace('\\', "/");
        for body in &source.bodies {
            read += 1;
            for label in id_keyed_labels(body) {
                found.push(format!("{path}: {label}"));
            }
        }
    }
    assert!(read > 1000, "the scan read only {read} bodies");
    assert!(
        found.is_empty(),
        "these labels name an entry by its id; name it by its key and index through \
         entry_key (`sboms[0]`): {found:#?}"
    );
}

#[test]
fn an_id_keyed_label_is_found_in_every_spelling() {
    for body in [
        r#"fn f() { format!("sbom[{id}]: failed") }"#,
        r#"fn f() { format!("running {} (sbom[{}])", cmd, id) }"#,
        r#"fn f() { format!("upx[{}]: none", id_label) }"#,
        r#"fn f() { format!("archives[{archive_id}].files") }"#,
        r#"fn f() { bail!("x[{}] {}", cfg.resolved_id(), y) }"#,
        r#"fn f() { let s = "templated_files[default]"; }"#,
    ] {
        assert_eq!(id_keyed_labels(body).len(), 1, "{body}");
    }
    for body in [
        r#"fn f() { format!("sboms[{index}]: failed") }"#,
        r#"fn f() { format!("running {} ({})", cmd, label) }"#,
        r#"fn f() { format!("upx[{}].timeout", index) }"#,
        r#"fn f() { format!("{}[{}]", id, index) }"#,
        r#"fn f() { format!("id '{}' in crates[{}]", id, name) }"#,
        r#"fn f() { #[default] Foo }"#,
    ] {
        assert!(id_keyed_labels(body).is_empty(), "{body}");
    }
}
