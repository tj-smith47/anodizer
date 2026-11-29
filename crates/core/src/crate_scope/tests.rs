use super::*;
use crate::context::ContextOptions;
use std::process::Command;

fn ctx_at(root: &std::path::Path) -> Context {
    let options = ContextOptions {
        project_root: Some(root.to_path_buf()),
        ..Default::default()
    };
    Context::new(crate::config::Config::default(), options)
}

fn crate_cfg() -> CrateConfig {
    CrateConfig {
        name: "orphan".to_string(),
        path: ".".to_string(),
        tag_template: Some("orphan-v{{ .Version }}".to_string()),
        ..Default::default()
    }
}

fn git(root: &std::path::Path, args: &[&str]) {
    let out = crate::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.arg("-C")
                .arg(root)
                .args(args)
                .env("GIT_TERMINAL_PROMPT", "0");
            cmd
        },
        "git",
    );
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// On an untagged HEAD the release will create the crate's next tag, so
/// a planned version resolves that tag before any tag exists for it, and
/// the latest existing tag is left alone.
#[test]
fn a_planned_version_resolves_a_tag_that_does_not_exist_yet() {
    let tmp = tempfile::tempdir().unwrap();
    git(tmp.path(), &["init", "-q"]);
    git(
        tmp.path(),
        &[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ],
    );
    git(tmp.path(), &["tag", "orphan-v0.1.0"]);
    let mut ctx = ctx_at(tmp.path());
    assert_eq!(
        resolve_crate_tag(&ctx, &crate_cfg()).as_deref(),
        Some("orphan-v0.1.0")
    );
    ctx.planned_crate_versions
        .insert("orphan".to_string(), "0.2.0".to_string());
    assert_eq!(
        resolve_crate_tag(&ctx, &crate_cfg()).as_deref(),
        Some("orphan-v0.2.0")
    );
}

/// A crate with no tag renders in the root scope in a snapshot, a nightly
/// and a dry run, and stops a real run, in every helper that builds the
/// crate's own scope.
#[test]
fn a_crate_with_no_tag_takes_the_root_scope_only_where_nothing_is_sent() {
    let tmp = tempfile::tempdir().unwrap();
    git(tmp.path(), &["init", "-q"]);
    let config = crate::config::Config {
        crates: vec![
            CrateConfig {
                name: "alpha".to_string(),
                path: ".".to_string(),
                tag_template: Some("alpha-v{{ .Version }}".to_string()),
                ..Default::default()
            },
            CrateConfig {
                name: "beta".to_string(),
                path: ".".to_string(),
                tag_template: Some("beta-v{{ .Version }}".to_string()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let mode_ctx = |snapshot: bool, nightly: bool, dry_run: bool| {
        let options = ContextOptions {
            project_root: Some(tmp.path().to_path_buf()),
            snapshot,
            nightly,
            dry_run,
            ..Default::default()
        };
        let mut ctx = Context::new(config.clone(), options);
        ctx.template_vars_mut().set("Version", "9.9.9");
        ctx
    };
    for (label, snapshot, nightly, dry_run) in [
        ("snapshot", true, false, false),
        ("nightly", false, true, false),
        ("dry run", false, false, true),
    ] {
        let mut ctx = mode_ctx(snapshot, nightly, dry_run);
        let vars = crate_scoped_vars(&ctx, "alpha").expect(label);
        assert_eq!(
            vars.get("Version").map(String::as_str),
            Some("9.9.9"),
            "{label}"
        );
        let seen = with_own_crate_scope(&mut ctx, "alpha", |ctx| {
            Ok(ctx.template_vars().get("Version").cloned())
        })
        .expect(label);
        assert_eq!(seen.as_deref(), Some("9.9.9"), "{label}");
    }
    let mut real = mode_ctx(false, false, false);
    let err = crate_scoped_vars(&real, "alpha").err().expect("real run");
    assert!(format!("{err:#}").contains("crate 'alpha'"), "{err:#}");
    let err = with_own_crate_scope(&mut real, "alpha", |_| Ok(())).expect_err("real run");
    assert!(format!("{err:#}").contains("crate 'alpha'"), "{err:#}");
}

/// A repo with zero tags (rollback debris, fresh/shallow clone) must be
/// diagnosed as such, with remedies, rather than as a template mismatch.
#[test]
fn no_matching_tag_error_names_tagless_repo_and_remedies() {
    let tmp = tempfile::tempdir().unwrap();
    git(tmp.path(), &["init", "-q"]);
    let msg = no_matching_tag_error(&ctx_at(tmp.path()), &crate_cfg(), "version-sync/binstall");
    assert!(
        msg.contains("no release tag matching its tag_template")
            && msg.contains("no git tags at all")
            && msg.contains("git fetch --tags")
            && msg.contains("--snapshot")
            && msg.contains("orphan-v{{ .Version }}"),
        "got: {msg}"
    );
}

/// When tags exist but none match the template, the message must show the
/// template and a sample of the existing tags so the mismatch is visible.
#[test]
fn no_matching_tag_error_samples_existing_tags() {
    let tmp = tempfile::tempdir().unwrap();
    git(tmp.path(), &["init", "-q"]);
    git(
        tmp.path(),
        &[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "--allow-empty",
            "-q",
            "-m",
            "x",
        ],
    );
    git(tmp.path(), &["tag", "widget-v1.2.3"]);
    git(tmp.path(), &["tag", "widget-v1.2.4"]);
    let msg = no_matching_tag_error(&ctx_at(tmp.path()), &crate_cfg(), "a per-crate emission");
    assert!(
        msg.contains("cannot derive its version")
            && msg.contains("orphan-v{{ .Version }}")
            && msg.contains("nearest existing tags:")
            && msg.contains("widget-v1.2.4"),
        "got: {msg}"
    );
}

use crate::test_helpers::tag_families::{scope_mode_config, scope_mode_ctx, two_family_repo};

/// A context over `root` in `mode` whose root scope is the release of the
/// first crate, the way the release stage leaves it.
fn anchored_ctx(root: &std::path::Path, mode: &str, options: ContextOptions) -> Context {
    scope_mode_ctx(root, scope_mode_config(mode, |_| {}), options)
}

fn snapshot_scoped(ctx: &Context) -> Vec<(&'static str, Option<String>)> {
    crate_scoped_var_names()
        .into_iter()
        .map(|name| (name, ctx.template_vars().get(name).cloned()))
        .collect()
}

/// Every variable the release anchor sets for a crate's tag is one a crate
/// scope sets and restores, so no anchored variable can keep the first
/// crate's value inside another crate's scope.
#[test]
fn every_variable_the_anchor_sets_is_a_crate_scoped_variable() {
    let repo = two_family_repo();
    let ctx = anchored_ctx(repo.path(), "per-crate", ContextOptions::default());
    let app = ctx.config.find_crate("app").unwrap().clone();
    let (vars, _) = crate::release_tag::crate_tag_vars(&ctx, &app, "app-v2.0.0", None);
    let set: Vec<&str> = vars.iter().map(|(k, _)| *k).collect();
    let scoped = crate_scoped_var_names();
    for key in &set {
        assert!(
            scoped.contains(key),
            "{key} is anchored but not crate-scoped"
        );
    }
    for key in crate::release_tag::CRATE_TAG_VARS {
        assert!(
            set.contains(key),
            "{key} is listed but the anchor never sets it"
        );
    }
}

/// Inside a separately tagged crate's scope every variable equals what the
/// release anchor sets for that crate's own tag, the names are the crate's,
/// and the root values come back when the scope ends.
#[test]
#[serial_test::serial(cwd)]
fn a_crate_scope_carries_every_anchored_variable_and_restores_the_root() {
    let repo = two_family_repo();
    // The previous-tag search reads the repository the process runs in.
    let _cwd = crate::test_helpers::CwdGuard::new(repo.path()).unwrap();
    let mut ctx = anchored_ctx(repo.path(), "per-crate", ContextOptions::default());
    let root = snapshot_scoped(&ctx);

    let mut expected_ctx = anchored_ctx(repo.path(), "per-crate", ContextOptions::default());
    let app = expected_ctx.config.find_crate("app").unwrap().clone();
    crate::release_tag::anchor_crate_tag(
        &mut expected_ctx,
        &app,
        "app-v2.0.0",
        crate::test_helpers::test_logger(),
    );

    {
        let scope = own_crate_scope(&mut ctx, "app").unwrap();
        for key in crate::release_tag::CRATE_TAG_VARS {
            assert_eq!(
                scope.template_vars().get(key),
                expected_ctx.template_vars().get(key),
                "{key}"
            );
        }
        for key in ["ProjectName", "Name", "CrateName"] {
            assert_eq!(
                scope.template_vars().get(key).map(String::as_str),
                Some("app"),
                "{key}"
            );
        }
        assert_eq!(
            scope.template_vars().get("PreviousTag").map(String::as_str),
            Some("app-v1.9.0")
        );
        assert_eq!(
            scope
                .render_template("{{ .Tag }}/{{ .Version }}/m{{ .Major }}.{{ .Minor }}")
                .unwrap(),
            "app-v2.0.0/2.0.0/m2.0"
        );
        let vars = crate_scoped_vars(&scope, "app").unwrap();
        assert_eq!(vars.get("Tag").map(String::as_str), Some("app-v2.0.0"));
    }
    assert_eq!(snapshot_scoped(&ctx), root, "the root scope is restored");

    // A body that fails restores the root as well.
    let err = with_own_crate_scope(&mut ctx, "app", |_| -> Result<()> {
        anyhow::bail!("body failed")
    })
    .unwrap_err();
    assert_eq!(format!("{err:#}"), "body failed");
    assert_eq!(snapshot_scoped(&ctx), root, "restored after a failure");

    // The vars copy agrees with the guard.
    let vars = crate_scoped_vars(&ctx, "app").unwrap();
    for key in crate::release_tag::CRATE_TAG_VARS {
        assert_eq!(
            vars.get(key),
            expected_ctx.template_vars().get(key),
            "{key}"
        );
    }
}

/// With one tag for every crate (one crate, or a lockstep workspace) a
/// crate's scope is the run's own version with its `CrateName`, and the
/// root comes back when it ends.
#[test]
fn a_crate_scope_keeps_the_runs_version_in_single_and_lockstep_modes() {
    let repo = two_family_repo();
    for mode in ["single", "lockstep"] {
        let mut ctx = anchored_ctx(repo.path(), mode, ContextOptions::default());
        let root = snapshot_scoped(&ctx);
        {
            let scope = own_crate_scope(&mut ctx, "app").unwrap();
            assert_eq!(
                scope.template_vars().get("Tag").map(String::as_str),
                Some("v1.0.0"),
                "{mode}"
            );
            assert_eq!(
                scope.template_vars().get("CrateName").map(String::as_str),
                Some("app"),
                "{mode}"
            );
            assert_eq!(
                scope.render_template("{{ .Tag }}/{{ .Version }}").unwrap(),
                "v1.0.0/1.0.0",
                "{mode}"
            );
        }
        assert_eq!(snapshot_scoped(&ctx), root, "{mode}");
        let vars = crate_scoped_vars(&ctx, "app").unwrap();
        assert_eq!(
            vars.get("Version").map(String::as_str),
            Some("1.0.0"),
            "{mode}"
        );
    }
}

/// A tag that spells no version is refused naming the crate and the tag,
/// and a prerelease tag with build metadata sets each part.
#[test]
fn crate_template_overrides_read_every_part_of_the_tag_and_refuse_a_tag_with_no_version() {
    let repo = two_family_repo();
    let ctx = anchored_ctx(repo.path(), "per-crate", ContextOptions::default());
    let app = ctx.config.find_crate("app").unwrap().clone();
    let pre: std::collections::HashMap<&str, Option<String>> =
        crate_template_overrides(&ctx, &app, "app-v2.1.0-rc.1+b7")
            .unwrap()
            .into_iter()
            .collect();
    let get = |k: &str| pre.get(k).cloned().flatten();
    assert_eq!(get("Version").as_deref(), Some("2.1.0-rc.1+b7"));
    assert_eq!(get("Prerelease").as_deref(), Some("rc.1"));
    assert_eq!(get("BuildMetadata").as_deref(), Some("b7"));
    assert_eq!(get("Minor").as_deref(), Some("1"));
    assert_eq!(get("CrateName").as_deref(), Some("app"));

    let err = crate_template_overrides(&ctx, &app, "app-latest").unwrap_err();
    let message = format!("{err:#}");
    assert!(
        message.contains("'app'") && message.contains("app-latest"),
        "{message}"
    );
}

/// A dry run of separately tagged crates warns for a selected crate with no
/// release tag and records the warning for the summary; a run with one tag,
/// and a real run, report nothing here.
#[test]
fn a_dry_run_reports_each_untagged_crate_once_in_the_log_and_the_summary() {
    let repo = two_family_repo();
    git(repo.path(), &["tag", "-d", "app-v2.0.0", "app-v1.9.0"]);
    for (mode, dry_run, expected) in [
        ("per-crate", true, 1usize),
        ("per-crate", false, 0),
        ("lockstep", true, 0),
        ("single", true, 0),
    ] {
        let options = ContextOptions {
            dry_run,
            ..Default::default()
        };
        let mut ctx = anchored_ctx(repo.path(), mode, options);
        let (log, capture) =
            crate::log::StageLogger::with_capture("release", crate::log::Verbosity::Normal);
        report_untagged_crates_in_dry_run(&mut ctx, &log);
        assert_eq!(
            ctx.release_stops.len(),
            expected,
            "{mode} dry_run={dry_run}"
        );
        let warned: Vec<String> = capture
            .all_messages()
            .into_iter()
            .filter(|(level, _)| *level == crate::log::LogLevel::Warn)
            .map(|(_, m)| m)
            .collect();
        assert_eq!(warned, ctx.release_stops, "{mode} dry_run={dry_run}");
        if expected == 1 {
            assert_eq!(
                ctx.release_stops[0],
                "crate 'app' has no release tag matching its tag_template \
                 'app-v{{ .Version }}'; this dry run renders its artifacts under the \
                 run's own tag core-v1.0.0 and version 1.0.0, and a real release would \
                 stop here."
            );
        }
    }
}

/// A top-level entry over one crate's artifacts renders in that crate's
/// scope; over several separately tagged crates it renders in the root and
/// says so.
#[test]
fn an_entry_over_several_separately_tagged_crates_warns_and_keeps_the_root() {
    let repo = two_family_repo();
    let mut ctx = anchored_ctx(repo.path(), "per-crate", ContextOptions::default());
    let (log, capture) =
        crate::log::StageLogger::with_capture("publish", crate::log::Verbosity::Normal);
    let sole = with_artifacts_crate_scope(&mut ctx, ["app", "app"], "npm", &log, |ctx| {
        Ok(ctx.template_vars().get("Tag").cloned())
    })
    .unwrap();
    assert_eq!(sole.as_deref(), Some("app-v2.0.0"));
    let mixed = with_artifacts_crate_scope(&mut ctx, ["app", "core"], "npm", &log, |ctx| {
        Ok(ctx.template_vars().get("Tag").cloned())
    })
    .unwrap();
    assert_eq!(mixed.as_deref(), Some("core-v1.0.0"));
    let warned: Vec<String> = capture
        .all_messages()
        .into_iter()
        .filter(|(level, _)| *level == crate::log::LogLevel::Warn)
        .map(|(_, m)| m)
        .collect();
    assert_eq!(
        warned,
        vec![
            "npm handles artifacts of crates app, core, which are tagged separately; it \
             renders under the run's own tag core-v1.0.0"
                .to_string()
        ]
    );
}

/// The line a pass prints for a repository-level entry another pass of
/// the run publishes is the one release-resilience.md quotes.
#[test]
fn the_owner_skip_line_quoted_in_the_resilience_docs_is_what_a_pass_prints() {
    let repo = two_family_repo();
    let ctx = anchored_ctx(repo.path(), "per-crate", ContextOptions::default());
    let (log, capture) =
        crate::log::StageLogger::with_capture("publish", crate::log::Verbosity::Verbose);
    report_owned_elsewhere(&ctx, &log, "mcp", &["core".to_string()]);
    let printed: Vec<String> = capture
        .all_messages()
        .into_iter()
        .map(|(level, m)| format!("{level:?} {m}"))
        .collect();
    assert_eq!(
        printed,
        vec![
            "Verbose skipped mcp — owned by crate 'core', published in the owner's pass only"
                .to_string()
        ]
    );
    let page = crate::test_helpers::docs_pages::read_docs_page("advanced/release-resilience.md");
    let page = page.split_whitespace().collect::<Vec<_>>().join(" ");
    let line = printed[0].trim_start_matches("Verbose ");
    assert!(
        page.contains(&format!("(`{line}` under `-v`)")),
        "the resilience page quotes the owner-skip line: {line}"
    );
}

/// The helpers this module defines that put a crate's own variables in
/// scope.
const SCOPE_HELPERS: &[&str] = &[
    "own_crate_scope",
    "own_crate_scope_if_tagged",
    "crate_scoped_vars",
    "crate_scoped_vars_if_tagged",
    "crate_vars_for_tag",
    "crate_artifact_version",
    "with_own_crate_scope",
    "with_crate_scope",
    "for_each_artifact_crate",
    "with_artifacts_crate_scope",
    "artifacts_crate_scope",
    "each_artifact_crate_vars",
    "for_each_publish_pass",
    "release_owner_vars",
    "CrateScope",
];

/// Functions of this module that tell a body which mode it runs in. A body
/// that asks has chosen its scope per mode: the code after the question runs
/// each crate in its own scope when the crates tag separately, and at the
/// root otherwise, where the root is every crate's scope.
const MODE_SWITCHES: &[&str] = &["crates_tagged_separately"];

/// Stage functions that run a body inside a crate scope, each defined by a
/// body that names a [`SCOPE_HELPERS`] entry or a wrapper listed before it.
const SCOPE_WRAPPERS: &[&str] = &[
    "with_published_crate_scope",
    "collect_pr_reconcile_targets",
    "with_validated_crate_scope",
    "validate_crate_scoped",
    "in_crate_scope_at",
    "in_recorded_scope",
];

/// Function bodies that read a version variable outside any crate scope,
/// each as (path suffix, impl type or empty for a free function, function,
/// reason). A listed body also stops the search up its callers' chains, so
/// an entry point listed here covers the bodies it alone calls.
const ROOT_SCOPE_BODIES: &[(&str, &str, &str, &str)] = &[
    (
        "stage-publish/src/npm/static_names.rs",
        "",
        "static_platform_names",
        "renders the platform name in a scope holding only each target's own variables (PLATFORM_NAME_VARS) and refuses a template that reads any other variable, in a default operand or a condition too, or calls a function that reads the environment, a file or the clock: the names tag rollback probes outside a release run",
    ),
    (
        "cli/src/commands/release/run.rs",
        "",
        "write_prepared_context",
        "records the run's own version in a prepared dist's context.json, as the determinism harness does for the dist it preserves; the publish-only run re-enters each crate's scope from its tag",
    ),
    (
        "cli/src/commands/release/split.rs",
        "",
        "run_split",
        "records the run's own variables in context.json for the merge, which re-enters each crate's scope from its tag",
    ),
    (
        "cli/src/commands/release/pipeline_run.rs",
        "",
        "render_release_notes_tmpl",
        "writes the run's one release-notes.md; handle_release_notes_override renders the template again in each separately tagged crate's scope",
    ),
    (
        "cli/src/commands/release/pipeline_run.rs",
        "",
        "apply_nightly_template_vars",
        "sets the run's synthesized nightly version, which every crate takes: a nightly has no crate tag",
    ),
    (
        "cli/src/commands/release/pipeline_run.rs",
        "",
        "apply_snapshot_template_vars",
        "sets the run's synthesized snapshot version, which every crate takes: a snapshot has no crate tag",
    ),
    (
        "cli/src/commands/release/milestones.rs",
        "",
        "milestone_names",
        "renders each released family's milestone from its tag at HEAD through crate_vars_for_tag when several families are released; with one family the run's tag is that family's",
    ),
    (
        "cli/src/commands/notify.rs",
        "",
        "run_with_ctx",
        "`anodizer notify` sends one operator message for the whole run in the run's scope; the announce stage calls the same announcers inside each released crate's scope",
    ),
    (
        "core/src/version.rs",
        "",
        "first_non_release_version",
        "checks the run's version, then each crate's own tag through resolve_crate_tag",
    ),
    (
        "core/src/release_tag.rs",
        "",
        "resolve_release_tag",
        "renders the tag template that decides a crate's tag, before a scope for that tag can exist",
    ),
    ("core/src/scm.rs", "", "release_url_template", TEMPLATE_TEXT),
    (
        "core/src/config/accessors.rs",
        "Config",
        "populate_derived_tag_templates",
        TEMPLATE_TEXT,
    ),
    (
        "core/src/git/tags/family.rs",
        "",
        "prefix_tag_template",
        TEMPLATE_TEXT,
    ),
    (
        "core/src/git/tags/family.rs",
        "",
        "per_crate_tag_family_template",
        TEMPLATE_TEXT,
    ),
    (
        "stage-release/src/publisher.rs",
        "GithubReleasePublisher",
        "missing_rollback_scope",
        "the preflight's rollback-credential check runs before any tag exists, over the releases the config would make; the repository and token templates name no release, and the gate over a recorded release reads each target inside in_recorded_scope",
    ),
    (
        "stage-release/src/publisher.rs",
        "GithubReleasePublisher",
        "preflight",
        "checks each release repository's reachability and token before any tag exists; the repository, token and fail_on_error templates name no release",
    ),
    (
        "stage-publish/src/reconcile_report.rs",
        "ReconcileReport",
        "probe_selected",
        "the preflight probe runs before any tag exists and checks the planned version; the publish dispatch reconciles again inside each pass's scope",
    ),
    (
        "stage-docker/src/promote.rs",
        "DockerPromoter",
        "promote",
        PROMOTE,
    ),
    (
        "stage-publish/src/npm/promote.rs",
        "NpmPromoter",
        "promote",
        PROMOTE,
    ),
    (
        "stage-publish/src/npm/promote.rs",
        "",
        "preflight",
        "renders only each top-level npms entry's token to see that one resolves; promote takes no crate selection and npms is a top-level list, so no crate's version is read",
    ),
    (
        "stage-snapcraft/src/promote.rs",
        "SnapcraftPromoter",
        "promote",
        PROMOTE,
    ),
    (
        "stage-release/src/promote.rs",
        "GithubReleasePromoter",
        "promote",
        PROMOTE,
    ),
    (
        "stage-release/src/promote.rs",
        "",
        "preflight",
        "checks that every release repository promote would flip resolves with a token; the repository and token templates name no release",
    ),
    (
        "stage-changelog/src/run.rs",
        "ChangelogStage",
        "run",
        "writes the run's one combined changelog under the run's tag; each crate's section renders in its own scope",
    ),
    (
        "stage-appbundle/src/lib.rs",
        "AppBundleStage",
        "run",
        PROJECT_NAME_RESTORE,
    ),
    (
        "stage-appimage/src/lib.rs",
        "AppImageStage",
        "run",
        PROJECT_NAME_RESTORE,
    ),
    (
        "stage-archive/src/run.rs",
        "ArchiveStage",
        "run",
        PROJECT_NAME_RESTORE,
    ),
    (
        "stage-dmg/src/lib.rs",
        "DmgStage",
        "run",
        PROJECT_NAME_RESTORE,
    ),
    (
        "stage-msi/src/lib.rs",
        "MsiStage",
        "run",
        PROJECT_NAME_RESTORE,
    ),
    (
        "stage-nsis/src/lib.rs",
        "NsisStage",
        "run",
        PROJECT_NAME_RESTORE,
    ),
    (
        "stage-pkg/src/stage.rs",
        "PkgStage",
        "run",
        PROJECT_NAME_RESTORE,
    ),
    ("stage-attest/src/lib.rs", "AttestStage", "run", TOP_LEVEL),
    (
        "stage-notarize/src/lib.rs",
        "NotarizeStage",
        "run",
        TOP_LEVEL,
    ),
    ("stage-upx/src/lib.rs", "UpxStage", "run", TOP_LEVEL),
    ("stage-sign/src/lib.rs", "DockerSignStage", "run", TOP_LEVEL),
    (
        "stage-sign/src/process/sign_configs.rs",
        "",
        "process_sign_configs",
        TOP_LEVEL,
    ),
    ("stage-sbom/src/stage.rs", "", "run_sbom", TOP_LEVEL),
    (
        "stage-announce/src/lib.rs",
        "",
        "env_requirements",
        ENV_REQUIREMENTS,
    ),
    (
        "stage-blob/src/lib.rs",
        "",
        "env_requirements",
        ENV_REQUIREMENTS,
    ),
    (
        "stage-notarize/src/lib.rs",
        "",
        "env_requirements",
        ENV_REQUIREMENTS,
    ),
    (
        "stage-sbom/src/stage.rs",
        "",
        "env_requirements",
        ENV_REQUIREMENTS,
    ),
    (
        "stage-sign/src/lib.rs",
        "",
        "docker_sign_env_requirements",
        ENV_REQUIREMENTS,
    ),
    (
        "stage-publish/src/uploads.rs",
        "UploadsPublisher",
        "requirements",
        ENV_REQUIREMENTS,
    ),
    (
        "stage-release/src/publisher.rs",
        "GithubReleasePublisher",
        "requirements",
        ENV_REQUIREMENTS,
    ),
    (
        "core/src/context/populate.rs",
        "Context",
        "populate_metadata_var",
        "fills the run's top-level `Metadata` variables once while the context is set up, before any crate scope exists",
    ),
    (
        "stage-blob/src/store.rs",
        "",
        "build_s3_store",
        "renders the bucket region, a connection setting that names no release, in its caller's scope",
    ),
    (
        "stage-publish/src/snapshot_validation.rs",
        "",
        "synthesized_version_fallback",
        "the synthesized snapshot or nightly version, which every crate takes",
    ),
    (
        "stage-publish/src/run_summary.rs",
        "RunSummary",
        "from_context_with_report",
        "the run summary is keyed on the run's own tag",
    ),
    (
        "stage-publish/src/preflight/checkers.rs",
        "",
        "run_preflight_inner",
        "runs before the tags exist and reads each crate's version from planned_crate_versions, the run's only for a crate with none planned",
    ),
];

/// The reason for a body that builds template text for a later render.
const TEMPLATE_TEXT: &str =
    "builds template text holding `{{ Version }}` for a later render and reads no variable itself";

/// The reason for a promote command.
const PROMOTE: &str = "renders for the version the promote command was given";

/// The reason for a packaging stage's `run`.
const PROJECT_NAME_RESTORE: &str = "saves the root `ProjectName` to restore it after the per-crate loop, which renders inside each crate's scope";

/// The reason for a stage driven by a top-level block.
const TOP_LEVEL: &str =
    "a top-level block belongs to no crate, so it renders in the run's own scope";

/// The reason for a requirements check.
const ENV_REQUIREMENTS: &str =
    "lists the tools and credentials the run needs before any stage runs, from the run's own scope";

/// The fewest version-reading bodies the scan may find. A count below it
/// means the matcher stopped seeing reads. It is never raised to admit a new
/// body: the scan names each new body that reads outside a scope.
const VERSION_READING_FLOOR: usize = 100;

/// The unit a source belongs to: core, a stage crate, a module of the
/// publish stage, or the release command. `crate_scope.rs` and its
/// submodules, which build the scopes, `context/render.rs`, whose render
/// methods take their caller's template and render it in their caller's
/// scope, and the test helpers are no unit.
fn scope_unit(path: &std::path::Path) -> Option<String> {
    let path = path.to_string_lossy().replace('\\', "/");
    let rel = &path[path.rfind("/crates/")? + "/crates/".len()..];
    let mut parts = rel.split('/');
    let krate = parts.next()?;
    if krate == "core" {
        let own = rel == "core/src/crate_scope.rs"
            || rel.starts_with("core/src/crate_scope/")
            || rel == "core/src/context/render.rs"
            || rel.starts_with("core/src/test_helpers/");
        return (!own).then(|| "core".to_string());
    }
    if krate == "stage-publish" {
        let rest: Vec<&str> = parts.skip(1).collect();
        let first = rest.first()?;
        return Some(if rest.len() > 1 {
            format!("stage-publish/{first}")
        } else {
            format!("stage-publish/{}", first.trim_end_matches(".rs"))
        });
    }
    if krate.starts_with("stage-") {
        return Some(krate.to_string());
    }
    rel.starts_with("cli/src/commands/release/")
        .then(|| "cli/release".to_string())
}

/// `word` appears in `text` as a whole identifier.
fn names_word(text: &str, word: &str) -> bool {
    let ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    text.match_indices(word).any(|(i, _)| {
        !text[..i].chars().next_back().is_some_and(ident)
            && !text[i + word.len()..].chars().next().is_some_and(ident)
    })
}

/// The byte offsets in `body` where it reads a crate-scoped variable
/// ([`crate_scoped_var_names`]): the run's version or tag, a render for a
/// given version, a template that is not a string literal (a config field)
/// handed to one of [`RENDER_CALLS`], a scoped variable read from the vars,
/// the vars rendered directly, or a string literal that names one inside
/// `{{ }}`. `in_literal[i]` holds for each byte inside a literal.
fn version_reads(
    body: &str,
    literals: &[std::ops::Range<usize>],
    in_literal: &[bool],
) -> Vec<usize> {
    let code = |p: &usize| !in_literal[*p];
    let mut at: Vec<usize> = Vec::new();
    for read in ["ctx.version()", "ctx.tag()", "render_template_for_version("] {
        at.extend(body.match_indices(read).map(|(i, _)| i).filter(code));
    }
    for render in RENDER_CALLS {
        for (i, call) in body.match_indices(render) {
            let arg = body[i + call.len()..]
                .trim_start()
                .trim_start_matches('&')
                .trim_start();
            let literal = arg.starts_with('"') || arg.starts_with("r\"") || arg.starts_with("r#");
            if !literal && code(&i) {
                at.push(i);
            }
        }
    }
    let names = crate_scoped_var_names();
    let vars_get = crate::test_helpers::test_sources::cached_regex(
        r#"template_vars\(\)\s*\.get\("([A-Za-z]+)"\)"#,
    );
    at.extend(
        vars_get
            .captures_iter(body)
            .filter(|c| names.contains(&c.get(1).map_or("", |m| m.as_str())))
            .filter_map(|c| c.get(0).map(|m| m.start()))
            .filter(code),
    );
    if body.contains("template_vars()") {
        for call in ["template::render(", "render_with_vars("] {
            at.extend(body.match_indices(call).map(|(i, _)| i).filter(code));
        }
    }
    at.extend(
        literals
            .iter()
            .filter(|span| {
                let lit = &body[(*span).clone()];
                lit.contains("{{") && names.iter().any(|v| names_variable(lit, v))
            })
            .map(|span| span.start),
    );
    at.sort_unstable();
    at.dedup();
    at
}

/// The `Context` methods that render a template their caller hands them
/// (`context/render.rs`), each as the call spelling read in a body.
const RENDER_CALLS: &[&str] = &[
    ".render_template(",
    ".render_url(",
    ".render_template_with_env(",
    ".render_template_opt(",
    ".render_template_strict(",
    ".skip_with_log(",
];

/// `var` appears in template text `lit` as a variable of its own, not as a
/// field of another value (`.Env.Version`).
fn names_variable(lit: &str, var: &str) -> bool {
    let ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    lit.match_indices(var).any(|(i, _)| {
        let before = &lit[..i];
        let whole = !before.chars().next_back().is_some_and(ident)
            && !lit[i + var.len()..].chars().next().is_some_and(ident);
        let field = before
            .strip_suffix('.')
            .is_some_and(|b| b.chars().next_back().is_some_and(ident));
        whole && !field
    })
}

/// The offset of the `}` that closes the block holding offset `from`, or
/// the end of `body`, with braces inside literals left out.
fn block_end(body: &str, in_literal: &[bool], from: usize) -> usize {
    let mut depth = 0usize;
    for (i, c) in body[from..].char_indices() {
        if in_literal[from + i] {
            continue;
        }
        match c {
            '{' => depth += 1,
            '}' if depth == 0 => return from + i,
            '}' => depth -= 1,
            _ => {}
        }
    }
    body.len()
}

/// The name a `let` binds the statement holding offset `at` to, if it is
/// one: `let scope = …` gives `scope`, `let _ = …` gives `_`.
fn bound_name(body: &str, in_literal: &[bool], at: usize) -> Option<String> {
    let start = body[..at]
        .char_indices()
        .rev()
        .find(|(i, c)| matches!(c, ';' | '{' | '}') && !in_literal[*i])
        .map_or(0, |(i, _)| i + 1);
    crate::test_helpers::test_sources::cached_regex(
        r"^\s*let\s+(?:mut\s+)?([A-Za-z_][A-Za-z0-9_]*)\b",
    )
    .captures(&body[start..at])
    .map(|c| c[1].to_string())
}

/// The start of the `let` whose initializer holds offset `at` inside a
/// branch (`let scope = if snapshot { CrateScope::unchanged(ctx) } else {
/// CrateScope::enter(…)? };`), so the guard covers the block the `let` sits
/// in. Each enclosing block is climbed while its opener is an `if`, an
/// `else`, a `match` or a match arm; a loop, a closure or a function body
/// stops the climb.
fn let_holding(body: &str, in_literal: &[bool], at: usize) -> Option<usize> {
    let bytes = body.as_bytes();
    let mut pos = at;
    loop {
        let mut depth = 0usize;
        let mut opener = None;
        for i in (0..pos).rev() {
            if in_literal[i] {
                continue;
            }
            match bytes[i] {
                b'}' => depth += 1,
                b'{' if depth == 0 => {
                    opener = Some(i);
                    break;
                }
                b'{' => depth -= 1,
                _ => {}
            }
        }
        let opener = opener?;
        // Only a value the block ends with is the block's value: a helper in
        // a statement of its own (`let _scope = …;`) stays in that block.
        let mut depth = 0usize;
        for i in pos..bytes.len() {
            if in_literal[i] {
                continue;
            }
            match bytes[i] {
                b'{' | b'(' | b'[' => depth += 1,
                b'}' if depth == 0 => break,
                b'}' | b')' | b']' => depth = depth.saturating_sub(1),
                b';' if depth == 0 => return None,
                _ => {}
            }
        }
        let mut depth = 0usize;
        let mut stmt = 0;
        for i in (0..opener).rev() {
            if in_literal[i] {
                continue;
            }
            match bytes[i] {
                b'}' => depth += 1,
                b'{' if depth == 0 => {
                    stmt = i + 1;
                    break;
                }
                b'{' => depth -= 1,
                b';' if depth == 0 => {
                    stmt = i + 1;
                    break;
                }
                _ => {}
            }
        }
        // A block statement (`if … { … }`) ends with no `;`, so the
        // statement holding the opener starts after the last such block.
        let mut depth = 0usize;
        let mut from = stmt;
        for i in stmt..opener {
            if in_literal[i] {
                continue;
            }
            match bytes[i] {
                b'{' => depth += 1,
                b'}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 && !body[i + 1..opener].trim_start().starts_with("else") {
                        from = i + 1;
                    }
                }
                _ => {}
            }
        }
        let head = body[from..opener].trim();
        if crate::test_helpers::test_sources::cached_regex(r"^let\s").is_match(head) {
            return Some(from + (body[from..].len() - body[from..].trim_start().len()));
        }
        let branch = crate::test_helpers::test_sources::cached_regex(
            r"(?s)^(?:if\b|match\b|.*\belse$|.*=>$)",
        );
        if !branch.is_match(head) {
            return None;
        }
        pos = stmt;
    }
}

/// The byte ranges of `body` a crate scope covers. Each scope helper or
/// wrapper named in code, after the signature (offset `start`), covers the
/// code after it to the end of the block holding it. A guard bound by `let`
/// stops at its `drop(…)`, and one bound to `_` at the end of its
/// statement, since Rust drops it there.
fn scope_extents(
    body: &str,
    in_literal: &[bool],
    start: usize,
    helpers: &[&str],
) -> Vec<std::ops::Range<usize>> {
    use crate::test_helpers::test_sources::cached_regex;
    let word = cached_regex(r"[A-Za-z_][A-Za-z0-9_]*");
    let mut extents = Vec::new();
    for m in word.find_iter(&body[start..]) {
        let at = start + m.start();
        if !helpers.contains(&m.as_str()) || in_literal[at] {
            continue;
        }
        let helper_at = at;
        let held = let_holding(body, in_literal, at);
        let at = held.unwrap_or(at);
        let mut end = block_end(body, in_literal, at);
        let name = match held {
            Some(l) => cached_regex(r"^let\s+(?:mut\s+)?([A-Za-z_][A-Za-z0-9_]*)\b")
                .captures(&body[l..])
                .map(|c| c[1].to_string()),
            None => bound_name(body, in_literal, at),
        };
        match name.as_deref() {
            Some("_") => {
                end = body[at..end]
                    .char_indices()
                    .find(|(i, c)| *c == ';' && !in_literal[at + i])
                    .map_or(end, |(i, _)| at + i);
            }
            Some(guard) => {
                // The guard ends where it is dropped, where it is moved into
                // a field or another binding (`h.g = guard;`, `H { g: guard
                // }`, `let other = guard;`), and, when it sits in a field of
                // the value the `let` binds (`H { g: Some(own_crate_scope(…)?)
                // }`), where that field is assigned (`h.g = None;`).
                let field = cached_regex(r"([A-Za-z_][A-Za-z0-9_]*)\s*:\s*(?:Some\s*\(\s*)?$")
                    .captures(&body[..helper_at])
                    .filter(|_| held.is_some())
                    .map(|c| c[1].to_string());
                let mut ends = vec![format!(r"\bdrop\(\s*{guard}\s*\)")];
                ends.push(format!(r"(?:[:=]|\bmove)\s*{guard}\s*[,;}}]"));
                // Passed by value to a call (`consume(guard);`), the guard is
                // moved into the callee and dropped there. A format macro
                // (`format!("{:?}", guard)`) borrows its arguments.
                ends.push(format!(r"[(,]\s*{guard}\s*[,)]"));
                if let Some(field) = field {
                    ends.push(format!(r"\b{guard}\s*\.\s*{field}\s*=[^=]"));
                }
                let from = body[at..end].find(';').map_or(end, |i| at + i);
                for pattern in ends {
                    if let Some(d) = cached_regex(pattern)
                        .find_iter(&body[from..end])
                        .map(|d| from + d.start())
                        .find(|d| !in_literal[*d] && !in_format_macro(body, in_literal, *d))
                    {
                        end = end.min(d);
                    }
                }
            }
            None => {}
        }
        extents.push(at..end);
    }
    extents
}

/// Whether the `(` or `,` at `at` sits directly in the argument list of a
/// format macro, which borrows its arguments.
fn in_format_macro(body: &str, in_literal: &[bool], at: usize) -> bool {
    use crate::test_helpers::test_sources::cached_regex;
    let bytes = body.as_bytes();
    let open = if bytes[at] == b'(' {
        Some(at)
    } else {
        let mut depth = 0usize;
        (0..at).rev().find(|&k| {
            if in_literal[k] {
                return false;
            }
            match bytes[k] {
                b')' | b']' | b'}' => depth += 1,
                b'(' | b'[' | b'{' if depth == 0 => return true,
                b'(' | b'[' | b'{' => depth -= 1,
                _ => {}
            }
            false
        })
    };
    open.filter(|&o| bytes[o] == b'(').is_some_and(|o| {
        cached_regex(
            r"\b(?:format|format_args|print|println|eprint|eprintln|write|writeln|panic|assert|assert_eq|assert_ne|debug_assert|debug_assert_eq|debug_assert_ne|unreachable|todo|unimplemented|trace|debug|info|warn|error|bail|anyhow|ensure)!\s*$",
        )
        .is_match(&body[..o])
    })
}

/// The `{` that the `}` at `close` closes.
fn block_open(body: &str, in_literal: &[bool], close: usize) -> Option<usize> {
    let bytes = body.as_bytes();
    let mut depth = 0usize;
    for k in (0..close).rev() {
        if in_literal[k] {
            continue;
        }
        match bytes[k] {
            b'}' => depth += 1,
            b'{' if depth == 0 => return Some(k),
            b'{' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// Where each name a body binds is in force, as `(name, extent)`:
///
/// - a function parameter (`name: Type` before the body's `{`): the whole body;
/// - a `let` statement's pattern: from the end of its statement to the end of
///   the block holding it, so a use before the `let` is the outer name;
/// - an `if let` / `while let` pattern (a `let` chain's too): from the end of
///   its value to the end of its block, so the later conditions of a chain
///   read it, or to the end of the arm when the `let` is a match guard's;
/// - a `for` pattern: the loop's block;
/// - a match arm's pattern (a struct pattern's shorthand fields included):
///   the arm;
/// - a closure's parameters: the closure's body.
///
/// A name bound there is a value of the body, so calling or passing it is no
/// use of a function of that name.
fn scoped_bindings<'a>(
    body: &'a str,
    in_literal: &[bool],
    start: usize,
) -> Vec<(&'a str, std::ops::Range<usize>)> {
    use crate::test_helpers::test_sources::cached_regex;
    let bytes = body.as_bytes();
    let code = |i: usize| !in_literal.get(i).copied().unwrap_or(false);
    // The first offset at depth 0 from `from` where `stop` holds; a bracket
    // that closes one opened before `from` ends the search.
    let pattern_end = |from: usize, stop: &dyn Fn(usize) -> bool| -> Option<usize> {
        let mut depth = 0i32;
        for (i, &byte) in bytes.iter().enumerate().skip(from) {
            if !code(i) {
                continue;
            }
            match byte {
                b'(' | b'[' | b'{' if !(depth == 0 && stop(i)) => depth += 1,
                b')' | b']' | b'}' if depth == 0 => return None,
                b')' | b']' | b'}' => depth -= 1,
                _ if depth == 0 && stop(i) => return Some(i),
                _ => {}
            }
        }
        None
    };
    // The offset just past the bracket closing the one at `open`.
    let close_of = |open: usize| -> usize {
        let mut depth = 0usize;
        for (i, &byte) in bytes.iter().enumerate().skip(open) {
            if !code(i) {
                continue;
            }
            match byte {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return i + 1;
                    }
                }
                _ => {}
            }
        }
        bytes.len()
    };
    // The end of the block holding `from`: the bracket that closes one
    // opened before it.
    let enclosing_end = |from: usize| -> usize {
        let mut depth = 0usize;
        for (i, &byte) in bytes.iter().enumerate().skip(from) {
            if !code(i) {
                continue;
            }
            match byte {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' if depth == 0 => return i,
                b')' | b']' | b'}' => depth -= 1,
                _ => {}
            }
        }
        bytes.len()
    };
    // The end of the expression starting at `from`: a block's closing brace,
    // else a depth-0 `,` or `;`, or the bracket it sits in.
    let expr_end = |from: usize| -> usize {
        let lead = from + (body[from..].len() - body[from..].trim_start().len());
        if bytes.get(lead) == Some(&b'{') {
            return close_of(lead);
        }
        pattern_end(lead, &|i| matches!(bytes[i], b',' | b';'))
            .unwrap_or_else(|| enclosing_end(lead))
    };
    // The block a condition starting at `from` guards, or the arm when a `=>`
    // comes first (a match guard's `if let`).
    let guarded = |from: usize| -> std::ops::Range<usize> {
        match pattern_end(from, &|i| bytes[i] == b'{' || body[i..].starts_with("=>")) {
            Some(i) if bytes[i] == b'{' => i..close_of(i),
            Some(i) => i..expr_end(i + 2),
            None => from..enclosing_end(from),
        }
    };
    // The names `body[from..to]` binds: every lower-case word that is not a
    // keyword, a path or field segment, a call or a struct pattern's field
    // name (`field: binding` binds `binding`).
    let names = |from: usize, to: usize| -> Vec<&'a str> {
        let mut pat = &body[from..to];
        if let Some(guard) = cached_regex(r"\sif\s").find(pat) {
            pat = &pat[..guard.start()];
        }
        let mut out = Vec::new();
        for m in cached_regex(r"[A-Za-z_]\w*").find_iter(pat) {
            let name = m.as_str();
            let before = pat[..m.start()].trim_end();
            let rest = pat[m.end()..].trim_start();
            if matches!(name, "mut" | "ref" | "_" | "box" | "in" | "let")
                || !code(from + m.start())
                || name.starts_with(|c: char| c.is_ascii_uppercase())
                || rest.starts_with(['(', '{', '!', ':'])
                || before.ends_with("::")
                || before.ends_with(['.', '\''])
            {
                continue;
            }
            out.push(name);
        }
        out
    };
    let mut out = Vec::new();
    // A name is bound over its scope and over the pattern that binds it, so
    // writing the pattern is no use either.
    let mut bind =
        |names: Vec<&'a str>, pattern: std::ops::Range<usize>, extent: std::ops::Range<usize>| {
            for name in names {
                out.push((name, pattern.clone()));
                out.push((name, extent.clone()));
            }
        };
    for c in
        cached_regex(r"[(,]\s*(?:mut\s+)?([A-Za-z_]\w*)\s*:\s*[&A-Za-z(\[]").captures_iter(body)
    {
        let m = c.get(1).expect("group 1");
        if m.start() < start && code(m.start()) {
            bind(vec![m.as_str()], 0..0, 0..bytes.len());
        }
    }
    for m in cached_regex(r"\bfor\s+").find_iter(body) {
        if !code(m.start()) || m.start() < start {
            continue;
        }
        let end = pattern_end(m.end(), &|i| {
            body[i..].starts_with("in")
                && !body[i + 2..].starts_with(|c: char| c.is_alphanumeric() || c == '_')
                && body[..i].ends_with(char::is_whitespace)
        });
        if let Some(end) = end {
            let block = pattern_end(end, &|i| bytes[i] == b'{')
                .map_or(end..enclosing_end(end), |open| open..close_of(open));
            bind(names(m.end(), end), m.end()..end, block);
        }
    }
    for m in cached_regex(r"\blet\s+").find_iter(body) {
        if !code(m.start()) {
            continue;
        }
        let end = pattern_end(m.end(), &|i| match bytes[i] {
            b'=' => !matches!(bytes.get(i + 1), Some(b'=' | b'>')),
            b':' => bytes.get(i + 1) != Some(&b':') && bytes[i - 1] != b':',
            b';' => true,
            _ => false,
        });
        let Some(end) = end else { continue };
        let extent = if cached_regex(r"(?:\b(?:if|while)|&&)\s*$").is_match(&body[..m.start()]) {
            // The value is read before the pattern binds, so the binding
            // starts after it: at the `&&` of the next condition, the block,
            // or a guard's `=>`.
            let value_end = pattern_end(end + 1, &|i| {
                bytes[i] == b'{' || body[i..].starts_with("&&") || body[i..].starts_with("=>")
            })
            .unwrap_or(end);
            value_end..guarded(end).end
        } else {
            let stmt = pattern_end(end, &|i| bytes[i] == b';').unwrap_or(bytes.len());
            stmt..enclosing_end(stmt)
        };
        bind(names(m.end(), end), m.end()..end, extent);
    }
    for m in cached_regex(r"=>").find_iter(body) {
        if !code(m.start()) {
            continue;
        }
        let mut depth = 0i32;
        let mut from = 0;
        for i in (0..m.start()).rev() {
            if !code(i) {
                continue;
            }
            // A `}` right before the arrow closes a struct pattern; any other
            // `}` at depth 0 ends the arm before, which needs no comma.
            let struct_close = bytes[i] == b'}' && body[i + 1..m.start()].trim().is_empty();
            match bytes[i] {
                b')' | b']' => depth += 1,
                b'}' if depth > 0 || struct_close => depth += 1,
                b'(' | b'[' | b'{' if depth > 0 => depth -= 1,
                b'(' | b'[' | b'{' | b'}' | b';' => {
                    from = i + 1;
                    break;
                }
                b',' if depth == 0 => {
                    from = i + 1;
                    break;
                }
                _ => {}
            }
        }
        bind(
            names(from, m.start()),
            from..m.start(),
            m.start()..expr_end(m.end()),
        );
    }
    for (i, &byte) in bytes.iter().enumerate() {
        if byte != b'|' || !code(i) || i < start {
            continue;
        }
        let lead = body[..i].trim_end();
        let opens = lead.ends_with(['(', ',', '=', '{', ';', '[', '>'])
            || cached_regex(r"\b(?:move|return|async)$").is_match(lead);
        if !opens || lead.ends_with("||") || matches!(bytes.get(i + 1), Some(b'|' | b'=')) {
            continue;
        }
        let Some(close) = pattern_end(i + 1, &|k| bytes[k] == b'|') else {
            continue;
        };
        let mut params = Vec::new();
        let mut from = i + 1;
        while from < close {
            let to = pattern_end(from, &|k| bytes[k] == b',' || k == close)
                .map_or(close, |k| k.min(close));
            let pat_end = pattern_end(from, &|k| {
                k == to
                    || (bytes[k] == b':' && bytes.get(k + 1) != Some(&b':') && bytes[k - 1] != b':')
            })
            .map_or(to, |k| k.min(to));
            params.extend(names(from, pat_end));
            from = to + 1;
        }
        let after = close + 1;
        let rest = body[after..].trim_start();
        let body_from = if rest.starts_with("->") {
            pattern_end(after, &|k| bytes[k] == b'{').unwrap_or(after)
        } else {
            after
        };
        bind(params, i..close, close..expr_end(body_from));
    }
    out
}

/// The closures of `body` a `let` binds, each as the byte range of the
/// closure and the name it is bound to: `let f = |c| …;`, and a closure
/// that is the value of a block a `let` binds (`let f = { …; |c| … };`).
fn bound_closures(body: &str, in_literal: &[bool]) -> Vec<(std::ops::Range<usize>, String)> {
    use crate::test_helpers::test_sources::cached_regex;
    let bytes = body.as_bytes();
    let let_head = cached_regex(
        r"^\s*let\s+(?:mut\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*(?::[^=]*)?=\s*(?:move\s+)?$",
    );
    // The start of the statement or tail expression holding offset `at`,
    // read back over balanced brackets.
    let expr_start = |at: usize| {
        let mut depth = 0usize;
        for i in (0..at).rev() {
            if in_literal[i] {
                continue;
            }
            match bytes[i] {
                b')' | b']' | b'}' => depth += 1,
                b'(' | b'[' | b'{' if depth == 0 => return i + 1,
                b'(' | b'[' | b'{' => depth -= 1,
                b';' if depth == 0 => return i + 1,
                _ => {}
            }
        }
        0
    };
    // The end of the expression starting at `from`: a depth-0 `,` or `;`,
    // or the bracket that closes the one it sits in.
    let expr_end = |from: usize| {
        let block = body[from..].trim_start().starts_with('{');
        let mut depth = 0usize;
        for i in from..bytes.len() {
            if in_literal[i] {
                continue;
            }
            match bytes[i] {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' if depth == 0 => return i,
                b')' | b']' | b'}' => {
                    depth -= 1;
                    if depth == 0 && block {
                        return i + 1;
                    }
                }
                b',' | b';' if depth == 0 => return i,
                _ => {}
            }
        }
        bytes.len()
    };
    let mut found = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'|' || in_literal[i] {
            i += 1;
            continue;
        }
        let lead = body[..i].trim_end();
        let field = cached_regex(r"(?:^|[^:])\b([A-Za-z_][A-Za-z0-9_]*)\s*:$")
            .captures(lead)
            .map(|c| c[1].to_string());
        let opens = lead.ends_with(['=', '(', ',', '{', ';', '['])
            || field.is_some()
            || cached_regex(r"\b(?:move|return)$").is_match(lead);
        if !opens || lead.ends_with("==") || lead.ends_with("!=") {
            i += 1;
            continue;
        }
        let params_end = if bytes.get(i + 1) == Some(&b'|') {
            i + 1
        } else {
            match (i + 1..bytes.len()).find(|&j| bytes[j] == b'|' && !in_literal[j]) {
                Some(j) => j,
                None => break,
            }
        };
        let mut from = params_end + 1;
        let rest = &body[from..];
        if let Some(arrow) = cached_regex(r"^\s*->[^{]*").find(rest) {
            from += arrow.end();
        }
        let end = expr_end(from);
        let start = if lead.ends_with("move") {
            lead.len() - "move".len()
        } else {
            i
        };
        // A closure stored in a field of a struct literal that a `let` or an
        // assignment binds (`h = Holder { f: |c| … };`) runs where the field
        // is called (`(h.f)(c)`), so it is named `<holder>.<field>`.
        if let Some(field) = field {
            let holder = expr_start(start)
                .checked_sub(1)
                .filter(|&k| bytes[k] == b'{')
                .and_then(|k| {
                    let from = expr_start(k);
                    cached_regex(
                        r"^\s*(?:let\s+(?:mut\s+)?)?([A-Za-z_][A-Za-z0-9_]*)\s*(?::[^=]*)?=\s*[A-Za-z_][A-Za-z0-9_:]*\s*$",
                    )
                    .captures(&body[from..k])
                    .map(|c| c[1].to_string())
                });
            if let Some(holder) = holder {
                found.push((start..end, format!("{holder}.{field}")));
            }
            i = end.max(i + 1);
            continue;
        }
        // Climb out of each block the closure is the value of.
        let (mut at, mut tail) = (start, end);
        let mut name = None;
        for _ in 0..4 {
            let head_from = expr_start(at);
            if let Some(c) = let_head.captures(&body[head_from..at]) {
                name = Some(c[1].to_string());
                break;
            }
            if !body[head_from..at].trim().is_empty() || !body[tail..].trim_start().starts_with('}')
            {
                break;
            }
            let close = tail + (body[tail..].len() - body[tail..].trim_start().len());
            let open = block_open(body, in_literal, close);
            match open {
                Some(k) => {
                    at = k;
                    tail = close + 1;
                }
                None => break,
            }
        }
        if let Some(name) = name {
            found.push((start..end, name));
        }
        i = end.max(i + 1);
    }
    found
}

/// One function body of the scan.
struct ScanBody {
    path: String,
    krate: String,
    /// The type of the `impl` block holding the function, empty for a free
    /// function.
    owner: String,
    /// The method sits in an `impl Trait for Type` block, so a call through
    /// a trait object reaches it without naming the type.
    of_trait: bool,
    /// Every identifier the body writes, its signature included, so a
    /// method call on a value of an inherent type is told by the type named.
    words: std::collections::BTreeSet<String>,
    name: String,
    unit: Option<String>,
    reads: bool,
    /// The line of the first read no scope in the body covers.
    bare_read: Option<String>,
    /// A `Stage::run` method, which the pipeline calls at the root: a
    /// dotted `.run(` in another body never names it.
    stage_run: bool,
    /// Each use of an identifier after the signature outside the literals,
    /// a field name and a nested `fn` name excluded.
    uses: Vec<Use>,
}

/// One use of an identifier in a body: how it is reached and whether a
/// scope in the body covers it.
struct Use {
    word: String,
    /// Written after `.` (a method call), after `self.`, or neither.
    dotted: bool,
    on_self: bool,
    /// The path written before it (`anodizer_stage_x::`, `Self::`), empty
    /// for none.
    prefix: String,
    /// Followed by `(`: a call, not a reference to the function as a value.
    call: bool,
    /// The body binds the word itself (a parameter, a `let`, a closure
    /// parameter, a `for` pattern), so a use of it that is no call names
    /// that binding.
    bound: bool,
    covered: bool,
}

/// The library name a workspace crate is imported by: `stage-x` gives
/// `anodizer_stage_x`.
fn lib_ident(krate: &str) -> String {
    format!("anodizer_{}", krate.replace('-', "_"))
}

/// Does `u`, a use in `caller`, reach the function of body `callee`? A
/// method is reached by a `.name(` call (`self.name(` only on its own type)
/// or a `Type::name` / `Self::name` path; a free function by its bare name
/// or a module path. Within its crate that is enough; from another crate the
/// path must name the callee's crate, or the caller's file must import the
/// word from it.
fn reaches(
    u: &Use,
    caller: &ScanBody,
    callee: &ScanBody,
    imports: &std::collections::BTreeMap<
        String,
        std::collections::BTreeMap<String, std::collections::BTreeSet<String>>,
    >,
) -> bool {
    let last = u
        .prefix
        .trim_end_matches("::")
        .rsplit("::")
        .next()
        .unwrap_or_default()
        .trim();
    let same = caller.krate == callee.krate;
    let lib = lib_ident(&callee.krate);
    let imported = |w: &str| {
        imports
            .get(&caller.path)
            .and_then(|i| i.get(w))
            .is_some_and(|libs| libs.contains(&lib))
    };
    let foreign = u.prefix.contains(&lib) || imported(&u.word);
    if u.dotted && !u.call {
        return false;
    }
    if !callee.owner.is_empty() {
        if u.dotted {
            if u.on_self {
                return same && caller.owner == callee.owner;
            }
            // A method of an inherent impl is called on a value of its type,
            // which the caller names (a parameter, a binding, a constructor)
            // or is a method of; a same-named method of another type is no
            // call of it.
            let receiver = callee.of_trait
                || caller.owner == callee.owner
                || caller.words.contains(&callee.owner);
            return receiver && (same || imported(&callee.owner));
        }
        if last == "Self" {
            return same && caller.owner == callee.owner;
        }
        return last == callee.owner && (same || u.prefix.contains(&lib) || imported(last));
    }
    if u.dotted || last.starts_with(|c: char| c.is_ascii_uppercase()) {
        return false;
    }
    if u.prefix.is_empty() && u.bound {
        return false;
    }
    // `extrafiles::resolve` reaches a `resolve` only in a source of the
    // `extrafiles` module (a re-export from a submodule included).
    if !last.is_empty()
        && !["crate", "self", "super", lib.as_str()].contains(&last)
        && !callee.path.contains(&format!("/{last}/"))
        && !callee.path.contains(&format!("/{last}.rs"))
    {
        return false;
    }
    same || foreign
}

impl ScanBody {
    fn shown(&self) -> String {
        if self.owner.is_empty() {
            self.name.clone()
        } else {
            format!("{}::{}", self.owner, self.name)
        }
    }
}

/// What the scan found: the bodies that read a version where no crate
/// scope covers the read and some path runs them outside one (path,
/// function), one line per such body naming the read and that path, the
/// stale allow-list entries, and the number of reading bodies.
#[derive(Debug, PartialEq)]
struct ScopeScan {
    bare: Vec<(String, String)>,
    details: Vec<String>,
    stale: Vec<(String, String)>,
    reading: usize,
}

/// The functions of `text` whose item carries a test-only `#[cfg(…)]`
/// ([`is_test_only_cfg`](crate::test_helpers::test_sources::is_test_only_cfg))
/// in the attribute and comment lines directly above it, so no production
/// build compiles them.
fn test_only_fns(text: &str) -> std::collections::BTreeSet<String> {
    use crate::test_helpers::test_sources::{cached_regex, is_test_only_cfg};
    let lines: Vec<&str> = text.lines().collect();
    let item = cached_regex(
        r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)",
    );
    let mut found = std::collections::BTreeSet::new();
    for (i, line) in lines.iter().enumerate() {
        let Some(name) = item.captures(line).map(|c| c[1].to_string()) else {
            continue;
        };
        let gated = lines[..i]
            .iter()
            .rev()
            .map(|l| l.trim_start())
            .take_while(|l| l.starts_with("#[") || l.starts_with("//"))
            .any(is_test_only_cfg);
        if gated {
            found.insert(name);
        }
    }
    found
}

/// Why a body can run outside every crate scope.
enum Unscoped {
    NoCaller,
    Cycle,
    From(usize),
}

/// Scan `sources` (path, production text, function bodies) for a body in
/// core, a stage or the release command that reads a crate-scoped variable
/// outside a crate scope.
///
/// A read is covered when a scope helper or wrapper named earlier in the
/// body is still in force there ([`scope_extents`]). A call is a use of the
/// callee's name in the same crate, or in another crate through a path or
/// an import, and it is covered the same way. A body runs unscoped when no
/// body calls it, when only a cycle no outside caller enters calls it, or
/// when a body that runs unscoped calls it at an uncovered site. A body that
/// runs unscoped and holds an uncovered read is reported.
fn scope_scan(
    sources: &[(std::path::PathBuf, String, Vec<String>)],
    allowed: &[(&str, &str, &str, &str)],
) -> ScopeScan {
    use crate::test_helpers::test_sources::{
        body_impls, cached_regex, impl_blocks, literal_spans, without_comments,
    };
    use std::collections::{BTreeMap, BTreeSet};
    let helpers: Vec<&str> = SCOPE_HELPERS
        .iter()
        .chain(SCOPE_WRAPPERS)
        .chain(MODE_SWITCHES)
        .copied()
        .collect();
    let word = cached_regex(r"[A-Za-z_][A-Za-z0-9_]*");
    let mut bodies: Vec<ScanBody> = Vec::new();
    let mut imports: BTreeMap<String, BTreeMap<String, BTreeSet<String>>> = BTreeMap::new();
    for (path, text, raw_bodies) in sources {
        let shown = path.to_string_lossy().replace('\\', "/");
        let Some(start) = shown.rfind("/crates/") else {
            continue;
        };
        let rel = shown[start + "/crates/".len()..].to_string();
        let krate = rel.split('/').next().unwrap_or_default().to_string();
        // A test-support module is compiled into a production build only by
        // a test feature (`cfg(any(test, feature = "test-support"))`), which
        // `declared_under_test_cfg` does not read as test-only.
        let test_support = rel.ends_with("/testing.rs") || rel.contains("/test_helpers/");
        if test_support || crate::test_helpers::test_sources::declared_under_test_cfg(path).is_ok()
        {
            continue;
        }
        let test_only = test_only_fns(text);
        let impls = impl_blocks(text);
        let stripped = without_comments(text);
        let mut used: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for m in cached_regex(r"(?s)\buse\s[^;]*;").find_iter(&stripped) {
            let words: Vec<&str> = word.find_iter(m.as_str()).map(|w| w.as_str()).collect();
            let libs: Vec<&str> = words
                .iter()
                .copied()
                .filter(|w| w.starts_with("anodizer_"))
                .collect();
            for w in &words {
                used.entry(w.to_string())
                    .or_default()
                    .extend(libs.iter().map(|l| l.to_string()));
            }
        }
        imports.insert(rel.clone(), used);
        let owners = body_impls(text, raw_bodies, &impls);
        for (raw, block) in raw_bodies.iter().zip(owners) {
            let (owner, stage, of_trait) = block.map_or((String::new(), false, false), |b| {
                (
                    b.owner.clone(),
                    cached_regex(r"\bStage\s+for\b").is_match(&b.header),
                    b.of_trait(),
                )
            });
            let body = without_comments(raw);
            let Some(name) = cached_regex(r"\bfn\s+([A-Za-z_][A-Za-z0-9_]*)")
                .captures(&body)
                .map(|c| c[1].to_string())
            else {
                continue;
            };
            if test_only.contains(&name) {
                continue;
            }
            let literals = literal_spans(&body);
            let mut in_literal = vec![false; body.len() + 1];
            for span in &literals {
                in_literal[span.clone()].fill(true);
            }
            let start = body.find('{').unwrap_or(body.len());
            let extents = scope_extents(&body, &in_literal, start, &helpers);
            let in_extent = |p: usize| extents.iter().any(|e| e.contains(&p));
            // A closure a `let` binds runs where it is called, so a use
            // inside it is covered when every call of it is.
            let closures = bound_closures(&body, &in_literal);
            let covered = |p: usize| {
                let Some((range, name)) = closures
                    .iter()
                    .filter(|(r, _)| r.contains(&p))
                    .min_by_key(|(r, _)| r.len())
                else {
                    return in_extent(p);
                };
                let pattern = match name.split_once('.') {
                    Some((holder, field)) => {
                        format!(r"\(\s*{holder}\s*\.\s*{field}\s*\)\s*\(")
                    }
                    None => format!(r"\b{name}\s*\("),
                };
                let calls: Vec<usize> = cached_regex(pattern)
                    .find_iter(&body[range.end..])
                    .map(|m| range.end + m.start())
                    .filter(|&c| {
                        !in_literal[c]
                            && !body[..c].trim_end().ends_with(['.', ':'])
                            && !body[..c].trim_end().ends_with("fn")
                    })
                    .collect();
                if calls.is_empty() {
                    in_extent(p)
                } else {
                    calls.iter().all(|&c| in_extent(c))
                }
            };
            let reads = version_reads(&body, &literals, &in_literal);
            let bare_read = reads.iter().copied().find(|&p| !covered(p)).map(|p| {
                let from = body[..p].rfind('\n').map_or(0, |i| i + 1);
                let to = body[p..].find('\n').map_or(body.len(), |i| p + i);
                body[from..to].trim().to_string()
            });
            let after = &body[start..];
            let path_before = cached_regex(r"((?:[A-Za-z_][A-Za-z0-9_]*\s*::\s*)+)$");
            let scopes = scoped_bindings(&body, &in_literal, start);
            let mut uses = Vec::new();
            for m in word.find_iter(after) {
                if in_literal[start + m.start()] {
                    continue;
                }
                let before = &after[..m.start()];
                let rest = after[m.end()..].trim_start();
                let lead = before.trim_end();
                let after_fn = lead.len() < before.len()
                    && lead.strip_suffix("fn").is_some_and(|p| {
                        !p.ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
                    });
                if after_fn {
                    continue;
                }
                if rest.starts_with(':') && !rest.starts_with("::") {
                    continue;
                }
                // `publisher::block` names a module, not the function `publisher`.
                if rest.starts_with("::") && !rest.starts_with("::<") {
                    continue;
                }
                let dotted = lead.ends_with('.') && !lead.ends_with("..");
                // A call of a closure or parameter bound earlier in the body
                // (`let resolve = |i| …; resolve(0)`) calls no function.
                let bound = scopes.iter().any(|(name, extent)| {
                    *name == m.as_str() && extent.contains(&(start + m.start()))
                });
                uses.push(Use {
                    word: m.as_str().to_string(),
                    dotted,
                    on_self: dotted && lead[..lead.len() - 1].trim_end().ends_with("self"),
                    prefix: path_before
                        .captures(before)
                        .map_or(String::new(), |c| c[1].to_string()),
                    call: rest.starts_with('(') || rest.starts_with("::<"),
                    bound,
                    covered: covered(start + m.start()),
                });
            }
            let words = word
                .find_iter(&body)
                .filter(|m| !in_literal[m.start()])
                .map(|m| m.as_str().to_string())
                .collect();
            bodies.push(ScanBody {
                path: rel.clone(),
                krate: krate.clone(),
                owner,
                of_trait,
                words,
                unit: scope_unit(path),
                reads: !reads.is_empty(),
                bare_read,
                stage_run: stage && name == "run",
                name,
                uses,
            });
        }
    }
    let n = bodies.len();
    let mut by_name: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (i, b) in bodies.iter().enumerate() {
        by_name.entry(b.name.as_str()).or_default().push(i);
    }
    let mut callees: Vec<Vec<(usize, bool)>> = vec![Vec::new(); n];
    let mut called = vec![false; n];
    for (c, caller) in bodies.iter().enumerate() {
        let mut edges: BTreeMap<usize, bool> = BTreeMap::new();
        for u in &caller.uses {
            for &k in by_name.get(u.word.as_str()).into_iter().flatten() {
                if k != c && !bodies[k].stage_run && reaches(u, caller, &bodies[k], &imports) {
                    *edges.entry(k).or_insert(true) &= u.covered;
                }
            }
        }
        for (k, covered) in edges {
            callees[c].push((k, covered));
            called[k] = true;
        }
    }
    let mut reached: Vec<bool> = called.iter().map(|c| !c).collect();
    let mut stack: Vec<usize> = (0..n).filter(|&k| reached[k]).collect();
    while let Some(c) = stack.pop() {
        for &(k, _) in &callees[c] {
            if !reached[k] {
                reached[k] = true;
                stack.push(k);
            }
        }
    }
    let entered = cycles_entered_from_outside(&callees, &reached);
    let mut why: Vec<Option<Unscoped>> = (0..n)
        .map(|k| {
            if !called[k] {
                Some(Unscoped::NoCaller)
            } else if !reached[k] && !entered[k] {
                Some(Unscoped::Cycle)
            } else {
                None
            }
        })
        .collect();
    let listed = |k: usize| {
        allowed.iter().any(|(suffix, owner, name, _)| {
            bodies[k].path.ends_with(suffix) && bodies[k].owner == *owner && bodies[k].name == *name
        })
    };
    let mut stack: Vec<usize> = (0..n).filter(|&k| why[k].is_some()).collect();
    while let Some(c) = stack.pop() {
        if listed(c) {
            continue;
        }
        for &(k, covered) in &callees[c] {
            if !covered && why[k].is_none() {
                why[k] = Some(Unscoped::From(c));
                stack.push(k);
            }
        }
    }
    let mut reading = 0;
    let mut bare = Vec::new();
    let mut details = Vec::new();
    let mut matched: BTreeSet<(String, String)> = BTreeSet::new();
    for (k, body) in bodies.iter().enumerate() {
        if why[k].is_none() {
            continue;
        }
        let entry = allowed.iter().find(|(suffix, owner, name, _)| {
            body.path.ends_with(suffix) && body.owner == *owner && body.name == *name
        });
        let calls_out = callees[k].iter().any(|&(_, covered)| !covered);
        if let Some((suffix, owner, name, _)) = entry
            && (body.bare_read.is_some() || calls_out)
        {
            matched.insert((suffix.to_string(), shown_name(owner, name)));
        }
    }
    for (k, body) in bodies.iter().enumerate() {
        if body.unit.is_none() || !body.reads {
            continue;
        }
        reading += 1;
        let (Some(read), Some(unscoped)) = (&body.bare_read, &why[k]) else {
            continue;
        };
        if listed(k) {
            continue;
        }
        let how = match unscoped {
            Unscoped::NoCaller => "no body calls it".to_string(),
            Unscoped::Cycle => {
                "only a cycle of bodies no outside caller enters calls it".to_string()
            }
            Unscoped::From(c) => {
                let mut chain = vec![format!("{} {}", bodies[*c].path, bodies[*c].shown())];
                let mut at = *c;
                while let Some(Unscoped::From(up)) = &why[at] {
                    if chain.len() > 8 {
                        break;
                    }
                    chain.push(format!("{} {}", bodies[*up].path, bodies[*up].shown()));
                    at = *up;
                }
                let root = match &why[at] {
                    Some(Unscoped::Cycle) => ", in a cycle no outside caller enters",
                    Some(Unscoped::NoCaller) => ", which no body calls",
                    _ => "",
                };
                let first = chain.remove(0);
                if chain.is_empty() {
                    format!("{first} calls it outside a crate scope{root}")
                } else {
                    format!(
                        "{first} calls it outside a crate scope, called from {}{root}",
                        chain.join(" <- ")
                    )
                }
            }
        };
        details.push(format!("{} {}: `{read}`: {how}", body.path, body.shown()));
        bare.push((body.path.clone(), body.shown()));
    }
    let stale = allowed
        .iter()
        .map(|(suffix, owner, name, _)| (suffix.to_string(), shown_name(owner, name)))
        .filter(|entry| !matched.contains(entry))
        .collect();
    ScopeScan {
        bare,
        details,
        stale,
        reading,
    }
}

/// For each body not reached from a body no one calls, whether a body
/// outside its cycle calls it: the bodies of a strongly connected component
/// of `callees` that some other component calls are entered from outside.
/// Only the components no other component calls run with no scope above
/// them.
fn cycles_entered_from_outside(callees: &[Vec<(usize, bool)>], reached: &[bool]) -> Vec<bool> {
    let n = callees.len();
    let mut callers: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (c, out) in callees.iter().enumerate() {
        for &(k, _) in out {
            callers[k].push(c);
        }
    }
    // Kosaraju: finish order over the callee edges, then components over the
    // caller edges in reverse finish order.
    let mut order = Vec::new();
    let mut seen = vec![false; n];
    for root in (0..n).filter(|&k| !reached[k]) {
        if seen[root] {
            continue;
        }
        seen[root] = true;
        let mut stack = vec![(root, 0usize)];
        while let Some((at, next)) = stack.pop() {
            if let Some(&(k, _)) = callees[at].get(next) {
                stack.push((at, next + 1));
                if !reached[k] && !seen[k] {
                    seen[k] = true;
                    stack.push((k, 0));
                }
            } else {
                order.push(at);
            }
        }
    }
    let mut component = vec![usize::MAX; n];
    for (id, &root) in order.iter().rev().enumerate() {
        if component[root] != usize::MAX {
            continue;
        }
        component[root] = id;
        let mut stack = vec![root];
        while let Some(at) = stack.pop() {
            for &c in &callers[at] {
                if !reached[c] && component[c] == usize::MAX {
                    component[c] = id;
                    stack.push(c);
                }
            }
        }
    }
    let mut entered_components = std::collections::BTreeSet::new();
    for (c, out) in callees.iter().enumerate() {
        for &(k, _) in out {
            if !reached[k] && (reached[c] || component[c] != component[k]) {
                entered_components.insert(component[k]);
            }
        }
    }
    (0..n)
        .map(|k| !reached[k] && entered_components.contains(&component[k]))
        .collect()
}

/// `Type::name` for a method, `name` for a free function.
fn shown_name(owner: &str, name: &str) -> String {
    if owner.is_empty() {
        name.to_string()
    } else {
        format!("{owner}::{name}")
    }
}

/// Every function body in a stage or the release command that reads a
/// crate-scoped variable runs inside a crate scope: it names a scope helper,
/// every body that calls it does, or it is listed in [`ROOT_SCOPE_BODIES`]
/// with its reason. Each wrapper is defined by a body that names a helper.
#[test]
fn every_body_that_reads_a_version_runs_in_a_crate_scope_or_names_its_reason() {
    use crate::test_helpers::test_sources::{production_corpus, without_comments};
    let corpus = production_corpus();
    let crate_scope_rs = corpus
        .iter()
        .find(|s| s.path.ends_with("core/src/crate_scope.rs"))
        .expect("crate_scope.rs");
    let defined = without_comments(&crate_scope_rs.text);
    for helper in SCOPE_HELPERS.iter().chain(MODE_SWITCHES) {
        assert!(
            defined.contains(&format!("pub fn {helper}"))
                || defined.contains(&format!("pub struct {helper}")),
            "{helper} is no helper of crate_scope.rs"
        );
    }
    for (i, wrapper) in SCOPE_WRAPPERS.iter().enumerate() {
        let names: Vec<&str> = SCOPE_HELPERS
            .iter()
            .chain(&SCOPE_WRAPPERS[..i])
            .copied()
            .collect();
        let defines = corpus.iter().flat_map(|s| &s.bodies).any(|b| {
            let b = without_comments(b);
            b.contains(&format!("fn {wrapper}"))
                && b.split_once('{')
                    .is_some_and(|(_, after)| names.iter().any(|h| names_word(after, h)))
        });
        assert!(
            defines,
            "{wrapper} is defined by no body that names a scope helper"
        );
    }
    let sources: Vec<(std::path::PathBuf, String, Vec<String>)> = corpus
        .iter()
        .map(|s| (s.path.clone(), s.text.clone(), s.bodies.clone()))
        .collect();
    let scan = scope_scan(&sources, ROOT_SCOPE_BODIES);
    assert!(
        scan.bare.is_empty(),
        "these bodies read a crate-scoped variable outside any crate scope; scope \
         each crate's reads ({}), or list the body with its reason:\n{}",
        SCOPE_HELPERS
            .iter()
            .chain(SCOPE_WRAPPERS)
            .copied()
            .collect::<Vec<_>>()
            .join(", "),
        scan.details.join("\n")
    );
    assert!(
        scan.stale.is_empty(),
        "these listed bodies run in a crate scope or read no version; remove them: {:?}",
        scan.stale
    );
    assert!(
        scan.reading >= VERSION_READING_FLOOR,
        "the scan found {} version-reading bodies, fewer than {VERSION_READING_FLOOR}: \
         the read matcher has stopped seeing reads; fix the matcher",
        scan.reading
    );
}

/// The body scan reads both ways: a bare read in any stage is reported
/// whatever else its file holds, and a read under a helper, under a wrapper,
/// or in a body every caller of which is scoped is not.
#[test]
fn the_body_scan_tells_a_scoped_read_from_a_bare_one() {
    use crate::test_helpers::test_sources::function_bodies;
    const PROBE: &str = "pub fn probe_bare(ctx: &anodizer_core::context::Context) -> String { ctx.render_template(\"{{ .Version }}\").unwrap_or_default() }\n";
    let scan = |files: &[(&str, &str)], allowed: &[(&str, &str, &str, &str)]| {
        let sources: Vec<(std::path::PathBuf, String, Vec<String>)> = files
            .iter()
            .map(|(p, t)| {
                (
                    std::path::PathBuf::from(format!("/w/crates/{p}")),
                    t.to_string(),
                    function_bodies(t),
                )
            })
            .collect();
        scope_scan(&sources, allowed)
    };
    let bare = |p: &str, n: &str| (p.to_string(), n.to_string());

    // The probe line appended to a stage whose file already scopes a body, a
    // stage that scopes nothing, and a new stage.
    let scoped_fn = "fn run(ctx: &mut Context) -> Result<()> {\n    let mut scope = own_crate_scope(ctx, \"a\")?;\n    let v = scope.version();\n    Ok(())\n}\n";
    for path in [
        "stage-upx/src/lib.rs",
        "stage-nfpm/src/builders.rs",
        "stage-zzz/src/lib.rs",
    ] {
        let text = format!("{scoped_fn}{PROBE}");
        assert_eq!(
            scan(&[(path, &text)], &[]).bare,
            vec![bare(path, "probe_bare")],
            "{path}"
        );
    }

    let found = |text: &str| scan(&[("stage-x/src/lib.rs", text)], &[]);
    for read in [
        "ctx.version()",
        "ctx.tag()",
        "ctx.render_template_for_version(t, v, \"\")",
        "ctx.template_vars().get(\"PreviousTag\")",
        "template::render(t, ctx.template_vars())",
        "ctx.render_template(\"{{ incpatch(v=Version) }}\")",
        "format!(\"{{{{ ProjectName }}}} {}\", k)",
    ] {
        let text = format!("pub fn f(ctx: &Context) {{\n    let _ = {read};\n}}\n");
        assert_eq!(
            found(&text).bare,
            vec![bare("stage-x/src/lib.rs", "f")],
            "{read}"
        );
        assert_eq!(found(&text).reading, 1, "{read}");
    }
    for unread in [
        "ctx.render_template(\"{{ .Env.HOME }}\")",
        "ctx.template_vars().get(\"Env\")",
        "\"Version\"",
        "\"{{ .Env.Version }}\"",
    ] {
        let text = format!("pub fn f(ctx: &Context) {{\n    let _ = {unread};\n}}\n");
        assert_eq!(found(&text).reading, 0, "{unread}");
    }

    // A read in a body every caller of which is in a scope, by a call or by
    // passing the function, through a helper or a wrapper, at any depth.
    let reached = "fn leaf(ctx: &Context) -> String {\n    ctx.version()\n}\n\
                   fn mid(ctx: &Context) -> String {\n    leaf(ctx)\n}\n\
                   pub fn top(ctx: &mut Context) -> Result<()> {\n    with_crate_scope(ctx, c, r, |ctx| Ok(mid(ctx)))?;\n    Ok(())\n}\n\
                   fn passed(ctx: &Context, n: &str) -> String {\n    ctx.version()\n}\n\
                   pub fn hands(ctx: &mut Context) -> Result<()> {\n    collect_pr_reconcile_targets(ctx, &names, passed)?;\n    Ok(())\n}\n";
    assert_eq!(found(reached).bare, Vec::<(String, String)>::new());
    assert_eq!(found(reached).reading, 2);

    // A module path segment that shares a reading function's name is no call
    // of it.
    let segment = "fn publisher(ctx: &Context) -> String {\n    ctx.version()\n}\n\
                   pub fn top(ctx: &mut Context) -> Result<()> {\n    with_crate_scope(ctx, c, r, |ctx| Ok(publisher(ctx)))?;\n    Ok(())\n}\n\
                   pub fn other(ctx: &Context) -> bool {\n    is_any(ctx, crate::homebrew::publisher::block)\n}\n";
    assert!(found(segment).bare.is_empty());
    // A call of a closure the body bound is no call of the function of that
    // name; a call before the binding is.
    let local = "fn resolve(ctx: &Context) -> String {\n    ctx.version()\n}\n\
                 pub fn top(ctx: &mut Context) -> Result<()> {\n    with_crate_scope(ctx, c, r, |ctx| Ok(resolve(ctx)))?;\n    Ok(())\n}\n\
                 pub fn other(n: i64) -> i64 {\n    let resolve = |i: i64| i + n;\n    resolve(1)\n}\n";
    assert!(found(local).bare.is_empty());
    let early = local.replace(
        "    let resolve = |i: i64| i + n;\n    resolve(1)",
        "    let _ = resolve(ctx);\n    let resolve = |i: i64| i + n;\n    resolve(1)",
    );
    assert_eq!(
        found(&early).bare,
        vec![bare("stage-x/src/lib.rs", "resolve")]
    );
    let field = local.replace(
        "    let resolve = |i: i64| i + n;\n    resolve(1)",
        "    let t = T { resolve: resolve(ctx) };\n    t.n",
    );
    assert_eq!(
        found(&field).bare,
        vec![bare("stage-x/src/lib.rs", "resolve")]
    );
    let other_module = local.replace(
        "    let resolve = |i: i64| i + n;\n    resolve(1)",
        "    crate::extrafiles::resolve(n)",
    );
    assert!(found(&other_module).bare.is_empty());
    let shadowed = local.replace(
        "    let resolve = |i: i64| i + n;\n    resolve(1)",
        "    let resolve = resolve(ctx);\n    resolve.len() as i64",
    );
    assert_eq!(
        found(&shadowed).bare,
        vec![bare("stage-x/src/lib.rs", "resolve")]
    );

    // A name a destructuring pattern binds is a value, so passing it is no
    // use of the function of that name; the same pass with no binding is.
    let passes =
        |shape: &str| local.replace("    let resolve = |i: i64| i + n;\n    resolve(1)", shape);
    for shape in [
        "    for (k, resolve) in pairs {\n        keep(resolve);\n    }\n    0",
        "    match pair {\n        Some((_, resolve)) => keep(resolve),\n        None => 0,\n    }",
        "    match pair {\n        None => {\n            0\n        }\n        Some(resolve) if n > 0 => keep(resolve),\n    }",
        "    if let Some(resolve) = pick(n) {\n        keep(resolve);\n    }\n    0",
        "    let (k, resolve) = pair;\n    keep(resolve)",
        "    pairs.iter().map(|(k, resolve)| keep(resolve)).count() as i64",
        "    match x {\n        Foo { resolve, .. } => keep(resolve),\n    }",
        "    match x {\n        Foo { a, resolve, .. } => keep(resolve),\n        _ => 0,\n    }",
        "    match x {\n        Foo { inner: Bar { resolve }, .. } => keep(resolve),\n    }",
        "    let Foo { resolve, .. } = x;\n    keep(resolve)",
        "    let Foo { inner: resolve } = x;\n    keep(resolve)",
        "    let Some(resolve) = pick(n) else { return 0 };\n    keep(resolve)",
        "    if let Ok(ref resolve) = pick(n) {\n        keep(resolve);\n    }\n    0",
        "    while let Some(resolve) = pick(n) {\n        keep(resolve);\n    }\n    0",
        "    for (i, (k, resolve)) in pairs {\n        keep(resolve);\n    }\n    0",
        "    match pair {\n        all @ Some(resolve) => keep(resolve),\n        None => 0,\n    }",
        "    match pair {\n        Some(v) if let Some(resolve) = f(v) => keep(resolve),\n        _ => 0,\n    }",
        "    pairs.map(|((a, resolve), b)| keep(resolve)).count()",
        "    run(move |(a, resolve)| keep(resolve))",
        "    pairs.iter().map(|&resolve| keep(resolve)).count()",
        "    for &(k, resolve) in pairs {\n        keep(resolve);\n    }\n    0",
        "    pairs.map(|(a, resolve): (i64, i64)| -> i64 { keep(resolve) }).count()",
        "    if let Some(resolve) = pick(n) && let Some(b) = resolve(1) {\n        keep(b);\n    }\n    0",
        "    if let Some(resolve) = pick(n) && keep(resolve) > 0 {\n        keep(resolve);\n    }\n    0",
        "    while let Some(resolve) = pick(n) && let Some(b) = resolve(1) {\n        keep(b);\n    }\n    0",
    ] {
        assert!(found(&passes(shape)).bare.is_empty(), "{shape}");
    }
    // A name bound in one scope is the function again outside it: after a
    // match arm, an `if let` or `for` block or a closure, and before a `let`.
    for shape in [
        "    keep(resolve)",
        "    match pair {\n        Some(resolve) => keep(resolve),\n        None => 0,\n    };\n    keep(resolve)",
        "    if let Some(resolve) = pick(n) {\n        keep(resolve);\n    }\n    resolve(ctx)",
        "    for (k, resolve) in pairs {\n        keep(resolve);\n    }\n    resolve(ctx)",
        "    keep(resolve);\n    let (k, resolve) = pair;\n    0",
        "    pairs.map(|(a, resolve)| keep(resolve)).count();\n    keep(resolve)",
        "    match x {\n        Some(v) => keep(v),\n    };\n    keep(resolve)",
        "    {\n        let resolve = 1;\n        keep(resolve);\n    }\n    keep(resolve)",
        "    match x {\n        Foo { resolve: r } => keep(resolve),\n    }",
        "    if let Some(resolve) = resolve(ctx) {\n        keep(resolve);\n    }\n    0",
        "    if let Some(a) = pick(n) && let Some(resolve) = resolve(ctx) {\n        keep(resolve);\n    }\n    0",
        "    if let Some(resolve) = pick(n) && n > 0 {\n        keep(resolve);\n    } else {\n        keep(resolve);\n    }\n    0",
    ] {
        assert_eq!(
            found(&passes(shape)).bare,
            vec![bare("stage-x/src/lib.rs", "resolve")],
            "{shape}"
        );
    }

    // A second caller outside any scope, an anchor that restores nothing, and
    // a body no one calls are bare.
    let twice = format!("{reached}pub fn other(ctx: &Context) {{\n    let _ = mid(ctx);\n}}\n");
    assert_eq!(found(&twice).bare, vec![bare("stage-x/src/lib.rs", "leaf")]);
    // A function compiled only for tests is no production read; one gated on
    // another cfg is.
    let gated = "#[cfg(test)]\nfn f(ctx: &Context) -> String {\n    ctx.version()\n}\n";
    assert!(found(gated).bare.is_empty());
    let unix = "#[cfg(unix)]\nfn f(ctx: &Context) -> String {\n    ctx.version()\n}\n";
    assert_eq!(found(unix).bare, vec![bare("stage-x/src/lib.rs", "f")]);
    let anchored = "pub fn f(ctx: &mut Context) {\n    anchor_crate_tag(ctx, c, t, log);\n    let _ = ctx.version();\n}\n";
    assert_eq!(found(anchored).bare, vec![bare("stage-x/src/lib.rs", "f")]);

    // A call from another crate counts through a path or an import; a
    // same-named function of another crate called bare does not.
    let callee = (
        "stage-x/src/lib.rs",
        "pub fn leaf(ctx: &Context) -> String {\n    ctx.version()\n}\n",
    );
    let qualified = (
        "stage-y/src/lib.rs",
        "pub fn top(ctx: &mut Context) -> Result<()> {\n    let s = own_crate_scope(ctx, n)?;\n    let _ = anodizer_stage_x::leaf(&s);\n    Ok(())\n}\n",
    );
    assert!(scan(&[callee, qualified], &[]).bare.is_empty());
    let imported = (
        "stage-y/src/lib.rs",
        "use anodizer_stage_x::leaf;\n\npub fn top(ctx: &mut Context) -> Result<()> {\n    let s = own_crate_scope(ctx, n)?;\n    let _ = leaf(&s);\n    Ok(())\n}\n",
    );
    assert!(scan(&[callee, imported], &[]).bare.is_empty());
    let unrelated = (
        "stage-y/src/lib.rs",
        "pub fn top(ctx: &mut Context) -> Result<()> {\n    let s = own_crate_scope(ctx, n)?;\n    let _ = leaf(&s);\n    Ok(())\n}\n",
    );
    assert_eq!(
        scan(&[callee, unrelated], &[]).bare,
        vec![bare("stage-x/src/lib.rs", "leaf")]
    );

    // An allow-list entry covers its body and is stale once the body is
    // scoped or gone.
    let listed = [("stage-x/src/lib.rs", "", "probe_bare", "why")];
    let probe = scan(&[("stage-x/src/lib.rs", PROBE)], &listed);
    assert!(probe.bare.is_empty() && probe.stale.is_empty());
    let gone = scan(&[("stage-x/src/lib.rs", "fn f() {}\n")], &listed);
    assert_eq!(gone.stale, vec![bare("stage-x/src/lib.rs", "probe_bare")]);

    // Core, the stages and the release command are read; the module that
    // builds the scopes and other crates are not.
    assert_eq!(
        scan(&[("core/src/x.rs", PROBE)], &[]).bare,
        vec![bare("core/src/x.rs", "probe_bare")]
    );
    assert_eq!(scan(&[("core/src/crate_scope.rs", PROBE)], &[]).reading, 0);
    assert_eq!(scan(&[("cli/src/main.rs", PROBE)], &[]).reading, 0);
    let unit = |p: &str| scope_unit(std::path::Path::new(p));
    assert_eq!(
        unit("/w/crates/stage-publish/src/npm/publish.rs").as_deref(),
        Some("stage-publish/npm")
    );
    assert_eq!(
        unit("/w/crates/cli/src/commands/release/run.rs").as_deref(),
        Some("cli/release")
    );
    assert_eq!(
        unit("/w/crates/core/src/env_preflight.rs").as_deref(),
        Some("core")
    );
    assert_eq!(unit("/w/crates/core/src/test_helpers/mod.rs"), None);

    // A scope covers only the code after it, up to the end of its block or
    // the drop of its guard.
    let lexical = [
        (
            "after_drop",
            "pub fn f(ctx: &mut Context, n: &str) -> Result<String> {\n    {\n        let _scope = own_crate_scope(ctx, n)?;\n    }\n    Ok(ctx.render_template(\"{{ .Version }}\")?)\n}\n",
        ),
        (
            "before_enter",
            "pub fn f(ctx: &mut Context, n: &str) -> Result<String> {\n    let v = ctx.render_template(\"{{ .Version }}\")?;\n    let _scope = own_crate_scope(ctx, n)?;\n    Ok(v)\n}\n",
        ),
        (
            "explicit_drop",
            "pub fn f(ctx: &mut Context, n: &str) -> Result<String> {\n    let scope = own_crate_scope(ctx, n)?;\n    drop(scope);\n    Ok(ctx.version())\n}\n",
        ),
        (
            "dropped_at_once",
            "pub fn f(ctx: &mut Context, n: &str) -> Result<String> {\n    let _ = own_crate_scope(ctx, n)?;\n    Ok(ctx.version())\n}\n",
        ),
        (
            "helper_in_a_string",
            "pub fn f(ctx: &Context) -> Result<String> {\n    if ctx.version().is_empty() {\n        anyhow::bail!(\"call own_crate_scope before rendering\");\n    }\n    Ok(ctx.version())\n}\n",
        ),
        (
            "user_template",
            "pub fn f(ctx: &Context, cfg: &NfpmConfig) -> String {\n    ctx.render_template(cfg.file_name_template.as_deref().unwrap_or_default()).unwrap_or_default()\n}\n",
        ),
    ];
    for (case, text) in lexical {
        assert_eq!(
            found(text).bare,
            vec![bare("stage-x/src/lib.rs", "f")],
            "{case}"
        );
        assert_eq!(found(text).reading, 1, "{case}");
    }
    let inside = "pub fn f(ctx: &mut Context, n: &str) -> Result<String> {\n    let scope = own_crate_scope(ctx, n)?;\n    let v = scope.render_template(&cfg.name)?;\n    drop(scope);\n    Ok(v)\n}\n";
    assert!(found(inside).bare.is_empty());
    // A guard a `let` binds from a branch covers the block the `let` sits
    // in, after a block statement before it too; a guard a branch only
    // enters for its own block does not.
    let branch_let = "pub fn f(ctx: &mut Context, n: &str, snap: bool) -> Result<String> {\n    if snap {\n        log();\n    }\n    let mut scope = if snap {\n        CrateScope::unchanged(ctx)\n    } else {\n        own_crate_scope(ctx, n)?\n    };\n    let ctx: &mut Context = &mut scope;\n    Ok(ctx.version())\n}\n";
    assert!(
        found(branch_let).bare.is_empty(),
        "{:?}",
        found(branch_let).details
    );
    let match_let = "pub fn f(ctx: &Context, n: Option<&str>) -> Result<String> {\n    let vars = match n {\n        Some(n) => crate_scoped_vars(ctx, n)?,\n        None => ctx.template_vars().clone(),\n    };\n    Ok(render(\"{{ .Version }}\", &vars)?)\n}\n";
    assert!(
        found(match_let).bare.is_empty(),
        "{:?}",
        found(match_let).details
    );
    let branch_only = "pub fn f(ctx: &mut Context, n: &str, per: bool) -> Result<String> {\n    if per {\n        let _scope = own_crate_scope(ctx, n)?;\n        log();\n    }\n    Ok(ctx.version())\n}\n";
    assert_eq!(
        found(branch_only).bare,
        vec![bare("stage-x/src/lib.rs", "f")]
    );
    // A `Stage::run` is called by the pipeline at the root, never by a
    // dotted `.run(` in another body of its crate.
    let stage_run = "fn drive(p: &dyn Publisher, ctx: &mut Context) {\n    let _scope = own_crate_scope(ctx, \"a\");\n    p.run(ctx);\n}\n\
                     impl Stage for S {\n    fn run(&self, ctx: &mut Context) -> Result<()> {\n        let _ = ctx.version();\n        Ok(())\n    }\n}\n";
    assert_eq!(
        found(stage_run).bare,
        vec![bare("stage-x/src/lib.rs", "S::run")]
    );

    // A callee reached only from an uncovered call site of an unscoped
    // caller, a guard in a sibling branch included, is bare; so is a cycle
    // no outside caller enters.
    let sibling = "fn leaf(ctx: &Context) -> String {\n    ctx.version()\n}\n\
                   pub fn top(ctx: &mut Context, n: &str, per: bool) -> Result<String> {\n    if per {\n        let _scope = own_crate_scope(ctx, n)?;\n        return Ok(String::new());\n    }\n    Ok(leaf(ctx))\n}\n";
    let scan_sibling = found(sibling);
    assert_eq!(scan_sibling.bare, vec![bare("stage-x/src/lib.rs", "leaf")]);
    assert_eq!(
        scan_sibling.details,
        vec![
            "stage-x/src/lib.rs leaf: `ctx.version()`: stage-x/src/lib.rs top calls it \
             outside a crate scope, which no body calls"
                .to_string()
        ]
    );
    let cycle = "fn a(ctx: &Context, n: u32) -> String {\n    if n == 0 { ctx.version() } else { b(ctx, n - 1) }\n}\n\
                 fn b(ctx: &Context, n: u32) -> String {\n    a(ctx, n)\n}\n";
    let scan_cycle = found(cycle);
    assert_eq!(scan_cycle.bare, vec![bare("stage-x/src/lib.rs", "a")]);
    assert!(
        scan_cycle.details[0].ends_with("only a cycle of bodies no outside caller enters calls it"),
        "{:?}",
        scan_cycle.details
    );
    let entered = format!(
        "{cycle}pub fn top(ctx: &mut Context, n: &str) -> Result<()> {{\n    let s = own_crate_scope(ctx, n)?;\n    let _ = a(&s, 1);\n    Ok(())\n}}\n"
    );
    assert!(found(&entered).bare.is_empty());

    // An allow-list entry names the impl type, so a same-named method of
    // another type in the file is not covered by it.
    let methods = "pub struct Listed;\nimpl Publisher for Listed {\n    fn preflight(&self, ctx: &Context) -> String {\n        ctx.version()\n    }\n}\n\
                   pub(crate) struct Extra;\nimpl Extra {\n    pub(crate) fn preflight(&self, ctx: &Context) -> String {\n        ctx.version()\n    }\n}\n";
    let listed_method = [("stage-x/src/lib.rs", "Listed", "preflight", "why")];
    let by_type = scan(&[("stage-x/src/lib.rs", methods)], &listed_method);
    assert_eq!(
        by_type.bare,
        vec![bare("stage-x/src/lib.rs", "Extra::preflight")]
    );
    assert!(by_type.stale.is_empty());
    assert_eq!(
        crate::test_helpers::test_sources::impl_type("impl<'a> Announcer for Mattermost<'a> "),
        "Mattermost"
    );
    assert_eq!(
        crate::test_helpers::test_sources::impl_type(
            "impl<T: Clone> crate::x::Store<T>\nwhere T: Send\n"
        ),
        "Store"
    );

    // A method of an inherent impl is reached by a call on a value of its
    // type: a scoped `.preflight(` on a trait object does not reach a
    // same-named method of another type, which no body calls.
    let inherent = "pub struct GemFuryPublisher;\nimpl Publisher for GemFuryPublisher {\n    fn preflight(&self, ctx: &Context) -> String {\n        String::new()\n    }\n}\n\
                    fn drive(p: &dyn Publisher, ctx: &mut Context) {\n    let _scope = own_crate_scope(ctx, \"a\");\n    p.preflight(ctx);\n}\n\
                    pub(crate) struct ProbeExtra;\nimpl ProbeExtra {\n    pub(crate) fn preflight(&self, ctx: &Context) -> String {\n        ctx.version()\n    }\n}\n";
    let p3b = scan(&[("stage-publish/src/gemfury/publisher.rs", inherent)], &[]);
    assert_eq!(
        p3b.details,
        vec![
            "stage-publish/src/gemfury/publisher.rs ProbeExtra::preflight: `ctx.version()`: no body calls it"
                .to_string()
        ]
    );
    let typed_call = format!(
        "{inherent}fn drive_extra(x: &ProbeExtra, ctx: &mut Context) {{\n    let _scope = own_crate_scope(ctx, \"a\");\n    x.preflight(ctx);\n}}\n"
    );
    let reached = scan(
        &[("stage-publish/src/gemfury/publisher.rs", &typed_call)],
        &[],
    );
    assert!(reached.bare.is_empty(), "{:?}", reached.details);

    // A closure runs where it is called: one defined under a guard and
    // called after the guard's block is bare; one called under the guard
    // is not.
    let p7 = "pub fn probe(ctx: &mut Context, n: &str) -> Result<String> {\n    let f = {\n        let _scope = own_crate_scope(ctx, n)?;\n        |c: &Context| c.render_template(\"{{ .Version }}\")\n    };\n    f(ctx)\n}\n";
    assert_eq!(
        found(p7).details,
        vec![
            "stage-x/src/lib.rs probe: `|c: &Context| c.render_template(\"{{ .Version }}\")`: no body calls it"
                .to_string()
        ]
    );
    let called_inside = "pub fn probe(ctx: &mut Context, n: &str) -> Result<String> {\n    let v = {\n        let _scope = own_crate_scope(ctx, n)?;\n        let g = |c: &Context| c.render_template(\"{{ .Version }}\");\n        g(ctx)?\n    };\n    Ok(v)\n}\n";
    assert!(
        found(called_inside).bare.is_empty(),
        "{:?}",
        found(called_inside).details
    );
    let bound_after = "pub fn probe(ctx: &mut Context, n: &str) -> Result<String> {\n    let scope = own_crate_scope(ctx, n)?;\n    let g = |c: &Context| c.render_template(\"{{ .Version }}\");\n    drop(scope);\n    g(ctx)\n}\n";
    assert_eq!(
        found(bound_after).bare,
        vec![bare("stage-x/src/lib.rs", "probe")]
    );

    // A guard held in a field ends where the field is assigned or the
    // holder is dropped, and one moved into another binding ends at the
    // move.
    let p8 = "struct ProbeHolder {\n    guard: Option<CrateScope>,\n}\n\
              pub fn probe(ctx: &mut Context, n: &str) -> Result<String> {\n    let mut h = ProbeHolder { guard: Some(own_crate_scope(ctx, n)?) };\n    h.guard = None;\n    drop(h);\n    ctx.render_template(\"{{ .Version }}\")\n}\n";
    assert_eq!(
        found(p8).details,
        vec![
            "stage-x/src/lib.rs probe: `ctx.render_template(\"{{ .Version }}\")`: no body calls it"
                .to_string()
        ]
    );
    let field_reset = "pub fn probe(ctx: &mut Context, n: &str) -> Result<String> {\n    let mut h = ProbeHolder { guard: Some(own_crate_scope(ctx, n)?) };\n    h.guard = None;\n    ctx.render_template(\"{{ .Version }}\")\n}\n";
    assert_eq!(
        found(field_reset).bare,
        vec![bare("stage-x/src/lib.rs", "probe")]
    );
    let field_held = "pub fn probe(ctx: &mut Context, n: &str) -> Result<String> {\n    let h = ProbeHolder { guard: Some(own_crate_scope(ctx, n)?) };\n    let v = ctx.render_template(\"{{ .Version }}\");\n    drop(h);\n    v\n}\n";
    assert!(
        found(field_held).bare.is_empty(),
        "{:?}",
        found(field_held).details
    );
    let moved = "pub fn probe(ctx: &mut Context, n: &str, h: &mut Holder) -> Result<String> {\n    let scope = own_crate_scope(ctx, n)?;\n    h.guard = scope;\n    ctx.render_template(\"{{ .Version }}\")\n}\n";
    assert_eq!(found(moved).bare, vec![bare("stage-x/src/lib.rs", "probe")]);

    // A guard handed by value to a call is moved into the callee and ends
    // there; one handed by reference stays.
    let consumed = "pub fn top(ctx: &mut Context) -> Result<()> {\n    let scope = own_crate_scope(ctx, \"a\")?;\n    consume(scope);\n    let _ = ctx.version();\n    Ok(())\n}\n";
    assert_eq!(
        found(consumed).bare,
        vec![bare("stage-x/src/lib.rs", "top")]
    );
    assert_eq!(found(consumed).reading, 1);
    let lent = "pub fn top(ctx: &mut Context) -> Result<()> {\n    let scope = own_crate_scope(ctx, \"a\")?;\n    inspect(&scope, 1);\n    let _ = ctx.version();\n    Ok(())\n}\n";
    assert!(found(lent).bare.is_empty(), "{:?}", found(lent).details);
    // A format macro borrows its arguments, so a guard printed by one stays;
    // a call nested inside the macro still moves it.
    let printed = "pub fn top(ctx: &mut Context) -> Result<()> {\n    let scope = own_crate_scope(ctx, \"a\")?;\n    log(&format!(\"{:?}\", scope));\n    let _ = ctx.version();\n    Ok(())\n}\n";
    assert!(
        found(printed).bare.is_empty(),
        "{:?}",
        found(printed).details
    );
    let moved_in_macro = "pub fn top(ctx: &mut Context) -> Result<()> {\n    let scope = own_crate_scope(ctx, \"a\")?;\n    log(&format!(\"{:?}\", consume(scope)));\n    let _ = ctx.version();\n    Ok(())\n}\n";
    assert_eq!(
        found(moved_in_macro).bare,
        vec![bare("stage-x/src/lib.rs", "top")]
    );

    // A closure stored in a field of a struct a binding holds runs where
    // the field is called: after the guard's block it is bare, inside it
    // it is not.
    let stored = "pub fn top(ctx: &mut Context) -> Result<()> {\n    let h;\n    {\n        let mut scope = own_crate_scope(ctx, \"a\")?;\n        h = Holder { f: |ctx: &Context| ctx.version() };\n    }\n    let _ = (h.f)(ctx);\n    Ok(())\n}\n";
    assert_eq!(found(stored).bare, vec![bare("stage-x/src/lib.rs", "top")]);
    assert_eq!(found(stored).reading, 1);
    let stored_inside = "pub fn top(ctx: &mut Context) -> Result<()> {\n    let scope = own_crate_scope(ctx, \"a\")?;\n    let h = Holder { n: 1, f: |ctx: &Context| ctx.version() };\n    let _ = (h.f)(ctx);\n    Ok(())\n}\n";
    assert!(
        found(stored_inside).bare.is_empty(),
        "{:?}",
        found(stored_inside).details
    );
}

/// The `crate_scope_vars` shortcode names exactly the variables a crate's
/// scope sets, in order, and the pages that state the per-crate scope call
/// it.
#[test]
fn the_per_crate_pages_state_the_variables_a_crate_scope_sets() {
    use crate::test_helpers::docs_pages::{docs_pages, read_docs_page, repo_root};
    let shortcode = std::fs::read_to_string(
        repo_root().join("docs/site/templates/shortcodes/crate_scope_vars.md"),
    )
    .expect("the crate_scope_vars shortcode");
    let sentence = shortcode
        .split(". ")
        .find(|s| s.starts_with("These variables take that crate's values"))
        .expect("the variable list");
    let listed: Vec<&str> = sentence.split('`').skip(1).step_by(2).collect();
    assert_eq!(listed, crate_scoped_var_names());

    const PAGES: &[&str] = &[
        "advanced/monorepo.md",
        "packages/checksums.md",
        "packages/nfpm.md",
        "publish/artifactory.md",
        "publish/blob-storage.md",
        "publish/cloudsmith.md",
        "publish/gemfury.md",
        "publish/upload.md",
    ];
    let calling: Vec<String> = docs_pages()
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|p| read_docs_page(p).contains("crate_scope_vars("))
        .collect();
    assert_eq!(calling, PAGES);
}

#[test]
fn a_publish_pass_runs_per_separately_tagged_crate_and_restores_the_run() {
    use crate::test_helpers::tag_families::SCOPE_MODES;
    for mode in SCOPE_MODES {
        let repo = two_family_repo();
        let mut ctx = scope_mode_ctx(
            repo.path(),
            scope_mode_config(mode, |_| {}),
            ContextOptions::default(),
        );
        for (krate, file) in [("core", "c.tar.gz"), ("app", "a.tar.gz"), ("", "x.txt")] {
            ctx.artifacts.add(crate::artifact::Artifact {
                kind: crate::artifact::ArtifactKind::Archive,
                path: std::path::PathBuf::from(file),
                name: file.to_string(),
                target: None,
                crate_name: krate.to_string(),
                metadata: Default::default(),
                size: None,
            });
        }
        // (pass crate, selected crates, run selection, artifact names)
        type Pass = (Option<String>, Vec<String>, Vec<String>, Vec<String>);
        let mut passes: Vec<Pass> = Vec::new();
        let mut versions: Vec<(Option<String>, Option<String>)> = Vec::new();
        let root_version = ctx.template_vars().get("Version").cloned();
        for_each_publish_pass(&mut ctx, |ctx| {
            versions.push((
                publish_pass_crate(ctx),
                ctx.template_vars().get("Version").cloned(),
            ));
            passes.push((
                publish_pass_crate(ctx),
                ctx.options.selected_crates.clone(),
                run_selection(ctx).to_vec(),
                ctx.artifacts.all().iter().map(|a| a.name.clone()).collect(),
            ));
            Ok(())
        })
        .expect("passes");
        if mode == "per-crate" {
            assert_eq!(
                passes,
                vec![
                    (
                        Some("app".to_string()),
                        vec!["app".to_string()],
                        vec![],
                        vec!["a.tar.gz".to_string(), "x.txt".to_string()],
                    ),
                    (
                        Some("core".to_string()),
                        vec!["core".to_string()],
                        vec![],
                        vec!["c.tar.gz".to_string()],
                    ),
                ],
                "an artifact of no crate goes with the first pass alone"
            );
        } else {
            assert_eq!(passes.len(), 1, "{mode}: {passes:?}");
            assert_eq!(passes[0].0, None, "{mode}");
            assert_eq!(passes[0].3.len(), 3, "{mode}");
        }
        for (pass, version) in &versions {
            let expected = match pass {
                Some(krate) => Some(
                    crate::test_helpers::tag_families::scope_mode_version(mode, krate).to_string(),
                ),
                None => root_version.clone(),
            };
            assert_eq!(
                version, &expected,
                "{mode}: the pass for {pass:?} reads its crate's version"
            );
        }
        assert_eq!(
            ctx.template_vars().get("Version").cloned(),
            root_version,
            "{mode}: the run's version is restored"
        );
        assert!(ctx.publish_pass.is_none(), "{mode}");
        assert!(ctx.options.selected_crates.is_empty(), "{mode}");
        let names: Vec<&str> = ctx
            .artifacts
            .all()
            .iter()
            .map(|a| a.name.as_str())
            .collect();
        assert_eq!(names, vec!["c.tar.gz", "a.tar.gz", "x.txt"], "{mode}");

        let mut calls = 0;
        let err = for_each_publish_pass(&mut ctx, |_| {
            calls += 1;
            anyhow::bail!("boom")
        })
        .expect_err("the first error ends the loop");
        assert_eq!(format!("{err:#}"), "boom", "{mode}");
        assert_eq!(calls, 1, "{mode}");
        assert!(
            ctx.publish_pass.is_none(),
            "{mode}: restored after an error"
        );
        assert_eq!(ctx.artifacts.all().len(), 3, "{mode}");
    }
}

#[test]
fn a_publish_pass_is_not_split_again_and_needs_two_tagged_crates() {
    let repo = two_family_repo();
    let mut ctx = scope_mode_ctx(
        repo.path(),
        scope_mode_config("per-crate", |_| {}),
        ContextOptions::default(),
    );
    ctx.options.selected_crates = vec!["core".to_string()];
    assert!(
        publish_pass_crates(&ctx).is_empty(),
        "one selected crate runs once"
    );
    ctx.options.selected_crates.clear();
    assert_eq!(publish_pass_crates(&ctx), vec!["app", "core"]);
    ctx.publish_pass = Some(PublishPass {
        crate_name: "core".to_string(),
        run_selection: vec![],
        run_artifacts: Vec::new(),
    });
    assert!(publish_pass_crates(&ctx).is_empty(), "inside a pass");
}

/// The argument text of each `name(` call in `body`, read to its matching
/// parenthesis.
fn call_arguments(body: &str, name: &str) -> Vec<String> {
    let needle = format!("{name}(");
    let mut out = Vec::new();
    for (at, _) in body.match_indices(&needle) {
        let rest = &body[at + needle.len()..];
        let mut depth = 1usize;
        let end = rest.char_indices().find_map(|(i, ch)| {
            match ch {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
            (depth == 0).then_some(i)
        });
        if let Some(end) = end {
            out.push(rest[..end].trim().to_string());
        }
    }
    out
}

/// A workspace's `skip:` list reaches every per-crate publishing stage in
/// every run shape. `for_each_publish_pass` applies it around each pass and
/// around the run of one tagged crate (both through `with_workspace_skip`),
/// and every body that reports a deselected publisher whose work is one
/// object per crate (`p.name()` in the dispatch loop, or the token of such
/// a publisher, through `deselected_reason` or `report_deselected`) narrows the crate selection through `narrow_selection_for`
/// with the same argument, so crates sharing one tag drop the workspace's
/// crates alone. The announce stage reads `workspace_skip_reason` per crate,
/// and the release stage reads the workspace through
/// `release_turned_off_by_config` (`Config::repository_workspace_of`).
#[test]
fn every_per_crate_publishing_stage_reads_the_workspace_skip() {
    use crate::test_helpers::test_sources::{production_corpus, without_comments};
    let corpus = production_corpus();
    let body_of = |path_suffix: &str, fn_name: &str| -> String {
        corpus
            .iter()
            .filter(|s| s.path.ends_with(path_suffix))
            .flat_map(|s| s.bodies.iter())
            .find(|b| {
                b.contains(&format!("fn {fn_name}(")) || b.contains(&format!("fn {fn_name}<"))
            })
            .map(|b| without_comments(b))
            .unwrap_or_else(|| panic!("{path_suffix}: no fn {fn_name}"))
    };
    let pass = body_of("core/src/crate_scope.rs", "for_each_publish_pass");
    assert_eq!(
        pass.matches("with_workspace_skip(").count(),
        2,
        "for_each_publish_pass applies the workspace skip around each pass and around the one tagged crate"
    );
    assert!(
        body_of("stage-release/src/run.rs", "run").contains("plan_releases(")
            && body_of("stage-release/src/shared.rs", "plan_releases")
                .contains("release_skipped_by_config("),
        "stage-release/src/run.rs::run plans its releases through plan_releases (shared.rs), which reads each \
         crate's release skip through the one reader"
    );
    assert!(
        body_of(
            "core/src/crate_scope/release_skip.rs",
            "release_turned_off_by_config"
        )
        .contains("repository_workspace_of("),
        "release_turned_off_by_config reads each crate's workspace skip, through a \
         --workspace overlay too"
    );
    for (path, fn_name) in [
        ("stage-announce/src/run.rs", "announce_body"),
        (
            "stage-announce/src/render_check.rs",
            "validate_announce_templates",
        ),
    ] {
        let body = body_of(path, fn_name);
        assert!(
            body.contains("workspace_skip_reason("),
            "{path}::{fn_name} reads each crate's workspace skip"
        );
    }

    let mut narrowing: Vec<String> = Vec::new();
    for source in corpus {
        for body in &source.bodies {
            let body = without_comments(body);
            let reported = call_arguments(&body, "report_deselected")
                .into_iter()
                .filter_map(|a| a.rsplit(',').next().map(|n| n.trim().to_string()));
            for arg in call_arguments(&body, "deselected_reason")
                .into_iter()
                .chain(reported)
            {
                let per_crate = arg == "p.name()"
                    || arg
                        .strip_prefix('"')
                        .and_then(|a| a.strip_suffix('"'))
                        .is_some_and(publishes_each_crate);
                if !per_crate {
                    continue;
                }
                let place = format!("{}: deselected_reason({arg})", source.path.display());
                assert!(
                    call_arguments(&body, "narrow_selection_for")
                        .iter()
                        .any(|n| n.ends_with(&arg)),
                    "{place} reports a per-crate publisher without narrow_selection_for"
                );
                narrowing.push(place);
            }
        }
    }
    assert_eq!(
        narrowing.len(),
        3,
        "the dispatch loop, blob and snapcraft-publish: {narrowing:#?}"
    );
}

/// The `ReleaseURL` fallback the templates and monorepo pages quote renders
/// in the scope of a separately tagged crate this run did not release, where
/// the bare variable is an undefined-variable error, and renders the
/// crate's own URL in the scope of a crate it did release.
#[test]
fn the_release_url_fallback_quoted_in_the_docs_renders_where_release_url_is_not_defined() {
    use crate::test_helpers::docs_pages::read_docs_page;
    use crate::test_helpers::tag_families::{scope_mode_config, scope_mode_ctx, two_family_repo};
    let idiom = r#"{{ ReleaseURL or "" }}"#;
    let templates = read_docs_page("general/templates.md");
    let quoted: Vec<&str> = templates
        .lines()
        .filter(|l| l.contains("ReleaseURL or"))
        .collect();
    assert_eq!(quoted.len(), 1, "{quoted:#?}");
    let template = quoted[0]
        .trim_start()
        .strip_prefix("message_template: \"")
        .and_then(|l| l.strip_suffix('"'))
        .expect("the quoted line is a message_template")
        .replace("\\\"", "\"");
    assert!(template.ends_with(idiom), "{template}");
    assert!(
        read_docs_page("advanced/monorepo.md").contains(&format!("`{idiom}`")),
        "monorepo.md quotes the same fallback"
    );

    let repo = two_family_repo();
    let mut ctx = scope_mode_ctx(
        repo.path(),
        scope_mode_config("per-crate", |_| {}),
        crate::context::ContextOptions::default(),
    );
    ctx.stage_outputs
        .crate_release_urls
        .insert("core".to_string(), "https://example.com/core".to_string());
    let app = crate_scoped_vars(&ctx, "app").expect("app scope");
    assert_eq!(
        crate::template::render(&template, &app).expect("the fallback renders"),
        "app app-v2.0.0 "
    );
    assert!(
        crate::template::render("{{ ReleaseURL }}", &app).is_err(),
        "the bare variable is not defined in a crate this run did not release"
    );
    let core = crate_scoped_vars(&ctx, "core").expect("core scope");
    assert_eq!(
        crate::template::render(&template, &core).expect("renders"),
        "core core-v1.0.0 https://example.com/core"
    );
}

/// The resilience page states the owner order as [`PACKING_OWNER_ORDER`]
/// holds it, and each step decides the owner in that order.
#[test]
fn the_packing_owner_order_is_the_one_the_resilience_page_states_and_the_one_read() {
    let page = crate::test_helpers::docs_pages::read_docs_page("advanced/release-resilience.md");
    let (_, rest) = page
        .split_once("<!-- packing-owner-order -->\n")
        .expect("the page marks the order");
    let (list, _) = rest
        .split_once("<!-- /packing-owner-order -->")
        .expect("the marked order ends");
    let want: Vec<String> = PACKING_OWNER_ORDER
        .iter()
        .enumerate()
        .map(|(i, step)| format!("{}. {step}", i + 1))
        .collect();
    assert_eq!(list.lines().collect::<Vec<_>>(), want);

    fn archive(a: &crate::artifact::Artifact) -> bool {
        a.kind == crate::artifact::ArtifactKind::Archive
    }
    let packs = EntryPacks {
        artifact: archive,
        output: PackedOutput::Archives,
    };
    let repo = two_family_repo();
    let built = |name: &str| crate::artifact::Artifact {
        kind: crate::artifact::ArtifactKind::Archive,
        path: std::path::PathBuf::from(format!("dist/{name}.tar.gz")),
        name: format!("{name}.tar.gz"),
        target: None,
        crate_name: name.to_string(),
        metadata: Default::default(),
        size: None,
    };
    let binaries = |c: &mut crate::config::CrateConfig| {
        c.builds = Some(vec![crate::config::BuildConfig {
            binary: Some(c.name.clone()),
            ..Default::default()
        }]);
    };
    let ctx_of = |config| scope_mode_ctx(repo.path(), config, ContextOptions::default());
    // Step 2 before step 3: app built the archive, core only could.
    let mut ctx = ctx_of(scope_mode_config("per-crate", binaries));
    ctx.artifacts.add(built("app"));
    assert_eq!(packing_entry_owner(&ctx, None, &packs), "app");
    // Step 1: the ids name the candidates and their order.
    let ids = ["app".to_string(), "core".to_string()];
    let ctx = ctx_of(scope_mode_config("per-crate", binaries));
    assert_eq!(packing_entry_owner(&ctx, Some(&ids), &packs), "app");
    // Step 3: no artifact yet, so the first crate whose config packs one.
    assert_eq!(packing_entry_owner(&ctx, None, &packs), "core");
    // Step 3 passes over a crate that builds only a bare binary, and a named
    // crate whose build is skipped.
    let ctx = ctx_of(scope_mode_config("per-crate", |c| {
        binaries(c);
        if c.name == "core" {
            c.archives = crate::config::ArchivesConfig::Configs(
                serde_yaml_ng::from_str("- formats: [binary]").expect("archives"),
            );
        }
    }));
    assert_eq!(packing_entry_owner(&ctx, None, &packs), "app");
    let skipped_core = |c: &mut crate::config::CrateConfig| {
        binaries(c);
        if c.name == "core" {
            c.builds = serde_yaml_ng::from_str("- skip: true").expect("builds");
        }
    };
    let core_app = ["core".to_string(), "app".to_string()];
    let ctx = ctx_of(scope_mode_config("per-crate", skipped_core));
    assert_eq!(packing_entry_owner(&ctx, Some(&core_app), &packs), "app");
    // Step 4: the named crate packs nothing, and is still the one named.
    let core = ["core".to_string()];
    assert_eq!(packing_entry_owner(&ctx, Some(&core), &packs), "core");
    let macos = EntryPacks {
        artifact: archive,
        output: PackedOutput::MacosDownloads,
    };
    // Step 5: no crate builds a darwin target for a macOS download, while a
    // darwin target makes the crate a packer.
    let built_for = |target: &'static str| {
        move |c: &mut crate::config::CrateConfig| {
            c.builds = Some(vec![crate::config::BuildConfig {
                binary: Some(c.name.clone()),
                targets: Some(vec![target.to_string()]),
                ..Default::default()
            }]);
        }
    };
    let ctx = ctx_of(scope_mode_config(
        "per-crate",
        built_for("aarch64-apple-darwin"),
    ));
    assert_eq!(packing_entry_owners(&ctx, None, &macos), ["core", "app"]);
    let ctx = ctx_of(scope_mode_config(
        "per-crate",
        built_for("x86_64-unknown-linux-gnu"),
    ));
    assert_eq!(
        packing_entry_owners(&ctx, None, &macos),
        Vec::<String>::new()
    );
    assert_eq!(
        packing_entry_owner(&ctx, None, &macos),
        ctx.config.release_owner_crate_name()
    );
}

/// A run that builds a subset of the targets plans the owner the publish
/// names: a crate whose every build the run's target selection drops builds
/// nothing, so neither the plan (no artifacts yet) nor the publish (the
/// artifacts the kept builds made) picks it. Held in every config mode under
/// `--targets` and `--single-target`.
#[test]
fn a_run_building_a_target_subset_plans_the_owner_the_publish_names_in_every_config_mode() {
    use crate::partial::PartialTarget;
    fn archive(a: &crate::artifact::Artifact) -> bool {
        a.kind == crate::artifact::ArtifactKind::Archive
    }
    let packs = EntryPacks {
        artifact: archive,
        output: PackedOutput::Archives,
    };
    const LINUX: &str = "x86_64-unknown-linux-gnu";
    let repo = two_family_repo();
    let selection = |flag: &str| match flag {
        "--targets" => ContextOptions {
            partial_target: Some(PartialTarget::Targets(vec![LINUX.to_string()])),
            ..Default::default()
        },
        _ => ContextOptions {
            single_target: Some(LINUX.to_string()),
            ..Default::default()
        },
    };
    for mode in crate::test_helpers::tag_families::SCOPE_MODES {
        for flag in ["--targets", "--single-target"] {
            let config = scope_mode_config(mode, |c| {
                let target = if c.name == "core" {
                    "aarch64-apple-darwin"
                } else {
                    LINUX
                };
                c.builds = Some(vec![crate::config::BuildConfig {
                    binary: Some(c.name.clone()),
                    targets: Some(vec![target.to_string()]),
                    ..Default::default()
                }]);
            });
            let mut ctx = scope_mode_ctx(repo.path(), config, selection(flag));
            let planned = packing_entry_owner(&ctx, None, &packs);
            ctx.artifacts.add(crate::artifact::Artifact {
                kind: crate::artifact::ArtifactKind::Archive,
                path: std::path::PathBuf::from("dist/app.tar.gz"),
                name: "app.tar.gz".to_string(),
                target: Some(LINUX.to_string()),
                crate_name: "app".to_string(),
                metadata: Default::default(),
                size: None,
            });
            let published = packing_entry_owner(&ctx, None, &packs);
            assert_eq!(planned, published, "{mode} {flag}");
            assert_eq!(planned, "app", "{mode} {flag}");
        }
    }
    // With no target selection the darwin-only crate still builds, so it
    // keeps the first place a plan gives it.
    let config = scope_mode_config("lockstep", |c| {
        c.builds = Some(vec![crate::config::BuildConfig {
            binary: Some(c.name.clone()),
            targets: Some(vec!["aarch64-apple-darwin".to_string()]),
            ..Default::default()
        }]);
    });
    let ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
    assert_eq!(packing_entry_owner(&ctx, None, &packs), "core");
}

/// The bodies that may read a part of a crate's release skip itself: the one
/// reader of what the config turns off and the gate it asks. Every other
/// body asks [`release_skipped_by_config`] (or
/// [`release_turned_off_by_config`] for the config alone,
/// [`release_gate_skips`] for the gate alone).
const RELEASE_SKIP_READERS: &[(&str, &str)] = &[
    (
        "crates/core/src/crate_scope/release_skip.rs",
        "release_turned_off_by_config",
    ),
    (
        "crates/core/src/crate_scope/release_skip.rs",
        "release_gate_skips",
    ),
];

/// What part of the release skip `body` reads itself, if any: the release
/// block's `skip`, `nightly.publish_release`, `nightly.skip_if_no_changes`,
/// or a workspace's `skip:` for `release` / `github-release`.
fn release_skip_part(body: &str) -> Option<&'static str> {
    use crate::test_helpers::test_sources::{
        cached_regex, without_comments, without_comments_or_literals,
    };
    let code = without_comments_or_literals(body);
    if release_block_skip_read(&code) {
        return Some("the release block's `skip`");
    }
    if cached_regex(r"\.publish_release\b").is_match(&code) {
        return Some("`nightly.publish_release`");
    }
    if cached_regex(r"\.skip_if_no_changes\b").is_match(&code) {
        return Some("`nightly.skip_if_no_changes`");
    }
    let text = without_comments(body);
    if (text.contains("workspace_skip_reason(") || text.contains("repository_workspace_of("))
        && cached_regex(r#""(github-)?release""#).is_match(&text)
    {
        return Some("a workspace's `skip:` for the release");
    }
    None
}

/// Whether `code` reads the release block's `skip` field: directly off a
/// release value or a method chain on it (`c.release.as_ref().unwrap().skip`,
/// `release_cfg.skip`), off a name bound to one (`let r = …release…`,
/// `if let Some(r) = c.release.as_ref()`, a closure parameter over it such
/// as `.map(|r| &r.skip)`, a parameter typed `ReleaseConfig`), or by
/// destructuring `ReleaseConfig { skip, .. }`.
fn release_block_skip_read(code: &str) -> bool {
    use crate::test_helpers::test_sources::cached_regex;
    let chain = r"(\s*\.\s*\w+\s*\([^()]*\)\s*\??)*\s*\??\s*\.\s*skip\b";
    if cached_regex(format!(r"(\brelease(_cfg|_config)?|\.release){chain}")).is_match(code)
        || cached_regex(r"\bReleaseConfig\s*\{[^}]*\bskip\b").is_match(code)
    {
        return true;
    }
    let binders = [
        r"\blet\s+(?:mut\s+)?(?:Some\(\s*(?:ref\s+)?(\w+)\s*\)|(\w+))\s*(?::[^=;]*)?=[^;{]*\.release\b",
        r"\.release\b[^;]*?\.\s*(?:and_then|map|is_some_and|is_none_or|filter|map_or|map_or_else|inspect|iter|into_iter|for_each)\s*\([^|;]*\|\s*&?(?:mut\s+)?(\w+)\s*(?::[^|]*)?\|",
        r"\b(\w+)\s*:\s*&?\s*(?:'\w+\s+)?(?:Option\s*<\s*&?\s*)?(?:\w+::)*ReleaseConfig\b",
    ];
    let names: Vec<String> = binders
        .iter()
        .flat_map(|b| {
            cached_regex(*b)
                .captures_iter(code)
                .filter_map(|c| {
                    c.iter()
                        .skip(1)
                        .flatten()
                        .next()
                        .map(|m| m.as_str().to_string())
                })
                .collect::<Vec<_>>()
        })
        .collect();
    names
        .iter()
        .any(|name| cached_regex(format!(r"\b{}{chain}", regex::escape(name))).is_match(code))
}

/// The findings of the release-skip scan over `(path, bodies)`: a body
/// outside `readers` that reads a part of the skip itself, and a `readers`
/// entry no body matches.
fn release_skip_findings(
    sources: &[(String, Vec<String>)],
    readers: &[(&str, &str)],
) -> Vec<String> {
    let name_of = |body: &str| -> String {
        crate::test_helpers::test_sources::cached_regex(r"\bfn\s+(\w+)")
            .captures(body)
            .map(|c| c[1].to_string())
            .unwrap_or_default()
    };
    let mut findings = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for (path, bodies) in sources {
        for body in bodies {
            let Some(part) = release_skip_part(body) else {
                continue;
            };
            let name = name_of(body);
            if readers.iter().any(|(p, n)| path.ends_with(p) && *n == name) {
                seen.insert((path.clone(), name));
            } else {
                findings.push(format!(
                    "{path}: fn {name} reads {part} itself; ask \
                     crate_scope::release_skipped_by_config, the one reader of a crate's release skip"
                ));
            }
        }
    }
    for (p, n) in readers {
        if !seen
            .iter()
            .any(|(path, name)| path.ends_with(p) && name == n)
        {
            findings.push(format!("stale release skip reader: {p} fn {n}"));
        }
    }
    findings
}

/// A crate's release skip has one reader: every production body that reads
/// a part of it is the reader or the gate it asks.
#[test]
fn a_crates_release_skip_is_read_in_one_place() {
    let sources: Vec<(String, Vec<String>)> =
        crate::test_helpers::test_sources::production_corpus()
            .iter()
            .map(|s| {
                (
                    s.path.to_string_lossy().replace('\\', "/"),
                    s.bodies.clone(),
                )
            })
            .collect();
    let findings = release_skip_findings(&sources, RELEASE_SKIP_READERS);
    assert!(findings.is_empty(), "{}", findings.join("\n"));
}

#[test]
fn the_release_skip_scan_tells_the_one_reader_from_a_second_one() {
    let src = |path: &str, bodies: &[&str]| {
        (
            path.to_string(),
            bodies.iter().map(|b| b.to_string()).collect::<Vec<_>>(),
        )
    };
    let readers: &[(&str, &str)] = &[("crates/a/src/lib.rs", "reader")];
    let clean = vec![src(
        "crates/a/src/lib.rs",
        &[
            "fn reader() {\n    let s = release.skip.as_ref();\n    n.publish_release;\n}",
            "fn asker() {\n    release_skipped_by_config(ctx, c)?;\n}",
            "fn quoted() {\n    log(\"(nightly.publish_release: false)\");\n    // release.skip\n}",
            "fn other_stage() {\n    ctx.workspace_skip_reason(c, \"announce\");\n}",
            "fn literal() {\n    NightlyConfig { publish_release: Some(false), ..d };\n}",
            "fn other_skip() {\n    if let Some(r) = c.release.as_ref() {\n        r.tag.clone();\n    }\n    publish.skip.clone();\n}",
            "fn other_block() {\n    c.archives.iter().map(|a| &a.skip);\n}",
            "fn other_type(gate: &PublishConfig) {\n    gate.skip.as_ref();\n}",
        ],
    )];
    assert_eq!(release_skip_findings(&clean, readers), Vec::<String>::new());

    let second = vec![src(
        "crates/b/src/lib.rs",
        &[
            "fn gate() {\n    entry_inactive(ctx, Some(c), release_cfg.skip.as_ref());\n}",
            "fn top() {\n    c.release.as_ref().and_then(|r| r.skip.clone());\n}",
            "fn guarded() {\n    if release.as_ref()?.skip.is_some() {}\n}",
            "fn nightly() {\n    n.and_then(|n| n.publish_release);\n}",
            "fn changes() {\n    n.skip_if_no_changes == Some(true);\n}",
            "fn workspace() {\n    ctx.workspace_skip_reason(c, \"github-release\");\n}",
            "fn recorded() {\n    ctx.config.repository_workspace_of(c).map(|w| w.skip.contains(\"release\"));\n}",
            "fn if_let() {\n    if let Some(r) = c.release.as_ref() {\n        r.skip.clone();\n    }\n}",
            "fn mapped() {\n    c.release.as_ref().map(|r| &r.skip);\n}",
            "fn chained() {\n    c.release.as_ref().unwrap().skip.clone();\n}",
            "fn bound() {\n    let rel = c.release.as_ref().expect(\"x\");\n    rel.skip.is_some();\n}",
            "fn destructured() {\n    let ReleaseConfig { skip, .. } = cfg;\n}",
            "fn typed(gate: &ReleaseConfig) {\n    gate.skip.as_ref();\n}",
        ],
    )];
    let found = release_skip_findings(&second, readers);
    let names: Vec<&str> = found
        .iter()
        .map(|f| f.split("fn ").nth(1).unwrap().split(' ').next().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "gate",
            "top",
            "guarded",
            "nightly",
            "changes",
            "workspace",
            "recorded",
            "if_let",
            "mapped",
            "chained",
            "bound",
            "destructured",
            "typed",
            "reader"
        ],
        "{found:#?}"
    );
    assert_eq!(
        found.last().unwrap(),
        "stale release skip reader: crates/a/src/lib.rs fn reader"
    );
}

/// A `release.skip` that reads the version renders under the crate's own
/// version in every config mode, and, on a crate tagged on its own cadence
/// that has no release tag, a real run refuses it at skip evaluation naming
/// the crate and the key, while a dry run reads it as active.
#[test]
fn a_version_reading_release_skip_on_an_untagged_crate_is_refused_naming_the_crate_and_key() {
    use crate::test_helpers::git_test_ok;
    use crate::test_helpers::tag_families::{SCOPE_MODES, scope_mode_version};
    let reads_version = |c: &mut crate::config::CrateConfig| {
        c.release = Some(crate::config::ReleaseConfig {
            skip: Some(crate::config::StringOrBool::String(
                r#"{{ if eq .Version "1.0.0" }}true{{ end }}"#.to_string(),
            )),
            ..Default::default()
        });
    };
    let repo = two_family_repo();
    for mode in SCOPE_MODES {
        for dry_run in [false, true] {
            let ctx = scope_mode_ctx(
                repo.path(),
                scope_mode_config(mode, reads_version),
                ContextOptions {
                    dry_run,
                    ..Default::default()
                },
            );
            let skipped = release_skipped_by_config(&ctx, "app")
                .unwrap_or_else(|e| panic!("{mode} dry_run={dry_run}: {e:#}"));
            assert_eq!(
                skipped.is_some(),
                scope_mode_version(mode, "app") == "1.0.0",
                "{mode} dry_run={dry_run}: {skipped:?}"
            );
        }
    }

    // `app` has never been tagged: no `app-v*` tag exists anywhere.
    let repo = tempfile::tempdir().expect("tempdir");
    git_test_ok(repo.path(), &["init", "-q"]);
    git_test_ok(
        repo.path(),
        &["commit", "-q", "--allow-empty", "-m", "first"],
    );
    git_test_ok(repo.path(), &["tag", "core-v1.0.0"]);
    let ctx_of = |dry_run| {
        scope_mode_ctx(
            repo.path(),
            scope_mode_config("per-crate", reads_version),
            ContextOptions {
                dry_run,
                selected_crates: vec!["app".to_string()],
                ..Default::default()
            },
        )
    };
    let err = release_skipped_by_config(&ctx_of(false), "app")
        .expect_err("a real run refuses the gate it cannot read");
    assert_eq!(
        format!("{err:#}"),
        "release: cannot evaluate release.skip for crate 'app': it reads the version or tag, and crate 'app' has no release tag in this run; tag the crate, or write a release.skip that reads neither"
    );
    assert_eq!(
        release_skipped_by_config(&ctx_of(true), "app").expect("a dry run reads it"),
        None,
        "a dry run reads the gate as active"
    );
    assert_eq!(
        release_skipped_by_config(&ctx_of(false), "core").expect("core is tagged"),
        Some("release skipped for crate 'core'".to_string()),
        "the tagged crate's gate renders under core-v1.0.0"
    );
}

/// A release run holds its after lanes back for the one reason that applies:
/// `--prepare` always; with a GitHub release its config keeps, a run that
/// deselects github-release; with none, a `--publishers` run. A workspace
/// `skip:` (read crate by crate, or recorded by a `--workspace` overlay) and
/// a `release.skip` turn a release off, a crate outside the selection or
/// `only` does not count, and the top-level `release:` block is no crate's.
#[test]
fn the_after_lanes_are_held_for_the_one_reason_that_applies() {
    use AfterLanesHeld::*;
    let config = |yaml: &str| -> crate::config::Config {
        serde_yaml_ng::from_str(&format!("project_name: p\n{yaml}")).unwrap()
    };
    let released = "release:\n      github: { owner: o, name: p }\n";
    let flat = config(&format!(
        "crates:\n  - name: a\n    path: a\n    {released}  - name: b\n    path: b\n"
    ));
    let opts = |skip: &[&str], publishers: &[&str], selected: &[&str]| ContextOptions {
        skip_stages: skip.iter().map(|s| s.to_string()).collect(),
        publisher_allowlist: publishers.iter().map(|s| s.to_string()).collect(),
        selected_crates: selected.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    };
    let asks = |config: &crate::config::Config, o: ContextOptions, only: Option<&[String]>| {
        after_lanes_held(&Context::new(config.clone(), o), only)
    };
    assert_eq!(
        asks(&flat, opts(&[], &[], &[]), None),
        None,
        "github-release runs here"
    );
    assert_eq!(
        asks(&flat, opts(&[], &["github-release", "cargo"], &[]), None),
        None,
        "a --publishers list holding github-release publishes the release"
    );
    for o in [
        opts(&["release"], &[], &[]),
        opts(&["github-release"], &[], &[]),
        opts(&[], &["cargo"], &[]),
    ] {
        assert_eq!(
            asks(&flat, o, None),
            Some(AnotherRunPublishesTheRelease),
            "a's release is left to another run"
        );
    }
    let prepare = || ContextOptions {
        prepare: true,
        ..opts(&["release"], &[], &[])
    };
    assert_eq!(asks(&flat, prepare(), None), Some(Prepare));
    assert_eq!(
        asks(&flat, opts(&["release"], &[], &["b"]), None),
        None,
        "b has no release, and no --publishers list limits the run"
    );
    assert_eq!(
        asks(&flat, opts(&[], &["cargo"], &["b"]), None),
        Some(PublishersLeg),
        "b has no release; the run without --publishers fires them"
    );
    let only_b = ["b".to_string()];
    assert_eq!(
        asks(&flat, opts(&["release"], &[], &[]), Some(&only_b)),
        None
    );

    let top_level_only =
        config("release:\n  github: { owner: o, name: p }\ncrates:\n  - name: a\n    path: a\n");
    assert_eq!(
        asks(&top_level_only, opts(&["release"], &[], &[]), None),
        None,
        "the top-level release block is no crate's release"
    );
    assert_eq!(
        asks(&top_level_only, prepare(), None),
        Some(Prepare),
        "--prepare holds them whatever the release config"
    );

    let gated = config(
        "crates:\n  - name: a\n    path: a\n    release:\n      github: { owner: o, name: p }\n      skip: \"true\"\n",
    );
    assert_eq!(
        asks(&gated, opts(&["release"], &[], &[]), None),
        None,
        "release.skip"
    );
    assert_eq!(
        asks(&gated, opts(&[], &["cargo"], &[]), None),
        Some(PublishersLeg),
        "release.skip, limited by --publishers"
    );

    let workspaces = config(&format!(
        "workspaces:\n  - name: wa\n    skip: [release]\n    crates:\n      - name: a\n        path: a\n        {}",
        released.replace("\n    ", "\n        ")
    ));
    for (o, held) in [
        (opts(&["release"], &[], &[]), None),
        (opts(&[], &["cargo"], &[]), Some(PublishersLeg)),
    ] {
        assert_eq!(
            asks(&workspaces, o, None),
            held,
            "the workspace skips a's release"
        );
    }

    let mut overlaid = workspaces.clone();
    overlaid.record_repository_crates();
    overlaid.crates = overlaid.workspaces.take().unwrap()[0].crates.clone();
    assert_eq!(
        asks(&overlaid, opts(&["release"], &[], &[]), None),
        None,
        "the overlay's record still skips a's release"
    );
}

/// The root after lane fires once per tag: a run the operator split by
/// crate (`split_selection`) that does not carry the crate owning a shared
/// tag leaves it to the run that does, naming that crate. `a` and `b` share
/// `v{{ Version }}` (lockstep, and a `workspaces:` group before and after
/// its overlay); the owner is `b`, the crate with a GitHub release, or the
/// release owner when no crate's release is kept, or the first crate when
/// none has a `release:` block. A run that is not split, crates on their
/// own tag families, a run carrying the owner, a run whose owner's release
/// reaches it, and a single crate fire it.
#[test]
fn the_root_after_lane_is_left_to_the_run_that_carries_the_tags_owner() {
    let config = |yaml: &str| -> crate::config::Config {
        serde_yaml_ng::from_str(&format!("project_name: p\n{yaml}")).unwrap()
    };
    let crates = |tag_a: &str, tag_b: &str, b_extra: &str| {
        format!(
            "  - name: a\n    path: a\n    tag_template: \"{tag_a}\"\n  - name: b\n    path: b\n    tag_template: \"{tag_b}\"\n    release:\n      github: {{ owner: o, name: p }}\n{b_extra}"
        )
    };
    let shared = "v{{ Version }}";
    let no_release = config(
        "crates:\n  - name: a\n    path: a\n    tag_template: \"v{{ Version }}\"\n  - name: b\n    path: b\n    tag_template: \"v{{ Version }}\"\n",
    );
    let held_in = |config: &crate::config::Config,
                   selected: &[&str],
                   only: Option<&[String]>,
                   split: bool| {
        let o = ContextOptions {
            selected_crates: selected.iter().map(|s| s.to_string()).collect(),
            split_selection: split,
            ..Default::default()
        };
        root_after_lane_held(&Context::new(config.clone(), o), only)
    };
    let held = |config: &crate::config::Config, selected: &[&str], only: Option<&[String]>| {
        held_in(config, selected, only, true)
    };
    let b = Some("b".to_string());
    let lockstep = config(&format!("crates:\n{}", crates(shared, shared, "")));
    assert_eq!(held(&lockstep, &["a"], None), b, "lockstep --crate a");
    assert_eq!(
        held(&lockstep, &[], Some(&["a".to_string()])),
        None,
        "the publish run of a split dist selects every crate, so it publishes b's release"
    );
    assert_eq!(
        held(&lockstep, &["a", "b"], Some(&[])),
        None,
        "b's release reaches a run whose dist holds nothing of b"
    );
    assert_eq!(
        held(&no_release, &[], Some(&["b".to_string()])),
        Some("a".to_string()),
        "a split dist of b alone, with no release anywhere, leaves it to a's run"
    );
    assert_eq!(
        held_in(&lockstep, &[], Some(&["a".to_string()]), false),
        None,
        "a run nobody split fires it, whatever it builds"
    );
    assert_eq!(held(&lockstep, &["b"], None), None, "b's run fires it");
    assert_eq!(
        held(&lockstep, &["a", "b"], Some(&["a".to_string()])),
        None,
        "b's release reaches a run that selected b and builds only a"
    );
    assert_eq!(
        held_in(&lockstep, &[], None, false),
        None,
        "the whole release fires it"
    );

    let per_crate = config(&format!(
        "crates:\n{}",
        crates("a-v{{ Version }}", "b-v{{ Version }}", "")
    ));
    assert_eq!(
        held(&per_crate, &["a"], None),
        None,
        "a's tag is its own release"
    );

    let off = config(&format!(
        "crates:\n{}",
        crates(shared, shared, "      skip: \"true\"\n")
    ));
    assert_eq!(
        held(&off, &["a"], None),
        b,
        "with no release kept, the release owner b fires it"
    );
    assert_eq!(held(&off, &["b"], None), None, "on b's run");

    assert_eq!(held(&no_release, &["a"], None), None, "a owns it");
    assert_eq!(
        held(&no_release, &["b"], None),
        Some("a".to_string()),
        "b's run leaves it to a's"
    );

    let single = config("crates:\n  - name: a\n    path: .\n");
    assert_eq!(held(&single, &["a"], None), None, "one crate");

    let grouped = config(&format!(
        "workspaces:\n  - name: w\n    crates:\n{}",
        crates(shared, shared, "")
            .lines()
            .map(|l| format!("    {l}\n"))
            .collect::<String>()
    ));
    assert_eq!(held(&grouped, &["a"], None), b, "a workspaces: group");
    let mut overlaid = grouped.clone();
    overlaid.record_repository_crates();
    overlaid.crates = overlaid.workspaces.take().unwrap()[0].crates.clone();
    assert_eq!(held(&overlaid, &["a"], None), b, "after the overlay");
}
