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

/// The helpers this module defines that put a crate's own variables in
/// scope.
const SCOPE_HELPERS: &[&str] = &[
    "own_crate_scope",
    "own_crate_scope_if_tagged",
    "crate_scoped_vars",
    "crate_vars_for_tag",
    "crate_artifact_version",
    "with_own_crate_scope",
    "with_crate_scope",
    "for_each_artifact_crate",
    "with_artifacts_crate_scope",
    "artifacts_crate_scope",
    "each_artifact_crate_vars",
    "CrateScope",
];

/// Stage functions that run a body inside a crate scope, each defined by a
/// body that names a [`SCOPE_HELPERS`] entry or a wrapper listed before it.
const SCOPE_WRAPPERS: &[&str] = &[
    "with_published_crate_scope",
    "collect_pr_reconcile_targets",
    "with_validated_crate_scope",
    "validate_crate_scoped",
];

/// Function bodies that read a version variable outside any crate scope,
/// each as (path suffix, function, reason).
const ROOT_SCOPE_BODIES: &[(&str, &str, &str)] = &[
    (
        "cli/src/commands/release/split.rs",
        "run_split",
        "records the run's own variables in context.json for the merge, which re-enters each crate's scope from its tag",
    ),
    (
        "cli/src/commands/release/pipeline_run.rs",
        "render_release_notes_tmpl",
        "writes the run's one release-notes.md; handle_release_notes_override renders the template again in each separately tagged crate's scope",
    ),
    (
        "cli/src/commands/release/pipeline_run.rs",
        "apply_nightly_template_vars",
        "sets the run's synthesized nightly version, which every crate takes: a nightly has no crate tag",
    ),
    (
        "cli/src/commands/release/pipeline_run.rs",
        "apply_snapshot_template_vars",
        "sets the run's synthesized snapshot version, which every crate takes: a snapshot has no crate tag",
    ),
    (
        "stage-announce/src/announcers/mattermost.rs",
        "send",
        ANNOUNCER_METHOD,
    ),
    (
        "stage-announce/src/announcers/email.rs",
        "send",
        ANNOUNCER_METHOD,
    ),
    (
        "stage-announce/src/announcers/discourse.rs",
        "send",
        ANNOUNCER_METHOD,
    ),
    (
        "stage-announce/src/announcers/reddit.rs",
        "send",
        ANNOUNCER_METHOD,
    ),
    (
        "stage-announce/src/announcers/bluesky.rs",
        "send",
        ANNOUNCER_METHOD,
    ),
    (
        "stage-blob/src/store.rs",
        "build_s3_store",
        "renders the bucket region, a connection setting that names no release, in its caller's scope",
    ),
    (
        "stage-docker/src/promote.rs",
        "resolve_source_tag",
        "renders for the version the promote command was given",
    ),
    (
        "stage-publish/src/snapshot_validation.rs",
        "synthesized_version_fallback",
        "the synthesized snapshot or nightly version, which every crate takes",
    ),
    (
        "stage-publish/src/run_summary.rs",
        "from_context_with_report",
        "the run summary is keyed on the run's own tag",
    ),
    (
        "stage-publish/src/dispatch.rs",
        "ledger_fast_path",
        "reads a run summary by the run's own tag, the key from_context_with_report writes",
    ),
    (
        "stage-publish/src/schemastore/publish/execute.rs",
        "run_real",
        "one pull request carries every schema entry, so its branch is keyed on the run's version; each versioned schema is planned in its own crate's scope",
    ),
    (
        "stage-publish/src/gemfury/publisher.rs",
        "preflight",
        "a reachability probe, for which any version serves: a 404 counts as reachable",
    ),
    (
        "stage-publish/src/preflight/checkers.rs",
        "run_preflight_inner",
        "runs before the tags exist and reads each crate's version from planned_crate_versions, the run's only for a crate with none planned",
    ),
    (
        "stage-publish/src/preflight/simulation.rs",
        "run_cargo_publish_simulation_with",
        "reads each crate's planned version, the run's only for a crate with none planned",
    ),
];

/// The reason for an announcer method that reads a version.
const ANNOUNCER_METHOD: &str = "an `Announcer` method, which `dispatch_all_announcers` and `render_all_announcers` call inside the crate scope `announce_body` and `validate_announce_templates` open";

/// The number of function bodies in the stages and the release command that
/// read a version variable, so a new one is counted and classified.
const VERSION_READING_BODIES: usize = 131;

/// The unit a source belongs to: a stage crate, a module of the publish
/// stage, or the release command.
fn scope_unit(path: &std::path::Path) -> Option<String> {
    let path = path.to_string_lossy().replace('\\', "/");
    let rel = &path[path.rfind("/crates/")? + "/crates/".len()..];
    let mut parts = rel.split('/');
    let krate = parts.next()?;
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

/// A body reads a crate-scoped variable
/// ([`crate_scoped_var_names`]): the run's version or tag, a render for a
/// given version, a scoped variable read from the vars, the vars rendered
/// directly, or a string literal that names one inside `{{ }}`.
fn reads_a_version(text: &str) -> bool {
    const READS: &[&str] = &["ctx.version()", "ctx.tag()", "render_template_for_version("];
    if READS.iter().any(|r| text.contains(r)) {
        return true;
    }
    let names = crate_scoped_var_names();
    let vars_get = crate::test_helpers::test_sources::cached_regex(
        r#"template_vars\(\)\s*\.get\("([A-Za-z]+)"\)"#,
    );
    if vars_get
        .captures_iter(text)
        .any(|c| names.contains(&c.get(1).map_or("", |m| m.as_str())))
    {
        return true;
    }
    if (text.contains("template::render(") || text.contains("render_with_vars("))
        && text.contains("template_vars()")
    {
        return true;
    }
    crate::test_helpers::test_sources::literal_spans(text)
        .into_iter()
        .map(|span| &text[span])
        .any(|lit| lit.contains("{{") && names.iter().any(|v| names_variable(lit, v)))
}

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

/// One function body of the scan.
struct ScanBody {
    path: String,
    krate: String,
    name: String,
    unit: Option<String>,
    reads: bool,
    scoped: bool,
    /// Identifiers the body uses after its signature, a field name and a
    /// nested `fn` name excluded.
    uses: std::collections::BTreeSet<String>,
    /// Identifiers written after `::`.
    qualified: std::collections::BTreeSet<String>,
}

/// What the scan found: the bodies that read a version with no crate scope
/// over them (path, function), the stale allow-list entries, and the number
/// of reading bodies.
#[derive(Debug, PartialEq)]
struct ScopeScan {
    bare: Vec<(String, String)>,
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

/// Is body `k` inside a crate scope: it names a helper, or it has callers
/// and each of them is. A body already on `stack` is part of a cycle, which
/// adds no caller from outside it; a chain past 16 levels is read as
/// unscoped.
fn in_scope(
    k: usize,
    bodies: &[ScanBody],
    callers: &dyn Fn(usize) -> Vec<usize>,
    stack: &mut Vec<usize>,
    unscoped: &mut std::collections::BTreeSet<usize>,
) -> bool {
    if bodies[k].scoped {
        return true;
    }
    if unscoped.contains(&k) {
        return false;
    }
    if stack.contains(&k) {
        return true;
    }
    if stack.len() > 16 {
        return false;
    }
    let up = callers(k);
    stack.push(k);
    let scoped = !up.is_empty()
        && up
            .iter()
            .all(|&c| in_scope(c, bodies, callers, stack, unscoped));
    stack.pop();
    if !scoped {
        unscoped.insert(k);
    }
    scoped
}

/// Scan `sources` (path, production text, function bodies) for a body in a
/// stage or the release command that reads a crate-scoped variable outside
/// a crate scope. A body is in scope when it names a scope helper or
/// wrapper, or when every body that calls it is, at every level up; a call
/// is a use of its name in the same crate, or in another crate through a
/// path or an import. A body no one calls is in scope only by naming a
/// helper.
fn scope_scan(
    sources: &[(std::path::PathBuf, String, Vec<String>)],
    allowed: &[(&str, &str, &str)],
) -> ScopeScan {
    use crate::test_helpers::test_sources::{cached_regex, without_comments};
    use std::collections::{BTreeMap, BTreeSet};
    let helpers: Vec<&str> = SCOPE_HELPERS
        .iter()
        .chain(SCOPE_WRAPPERS)
        .copied()
        .collect();
    let word = cached_regex(r"[A-Za-z_][A-Za-z0-9_]*");
    let mut bodies: Vec<ScanBody> = Vec::new();
    let mut imports: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (path, text, raw_bodies) in sources {
        let shown = path.to_string_lossy().replace('\\', "/");
        let Some(start) = shown.rfind("/crates/") else {
            continue;
        };
        let rel = shown[start + "/crates/".len()..].to_string();
        let krate = rel.split('/').next().unwrap_or_default().to_string();
        if crate::test_helpers::test_sources::declared_under_test_cfg(path).is_ok() {
            continue;
        }
        let test_only = test_only_fns(text);
        let text = without_comments(text);
        let used: BTreeSet<String> = cached_regex(r"(?s)\buse\s[^;]*;")
            .find_iter(&text)
            .flat_map(|m| word.find_iter(m.as_str()).map(|w| w.as_str().to_string()))
            .collect();
        imports.insert(rel.clone(), used);
        for raw in raw_bodies {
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
            let after = body.find('{').map_or("", |i| &body[i..]);
            let mut uses = BTreeSet::new();
            let mut qualified = BTreeSet::new();
            for m in word.find_iter(after) {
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
                if before.ends_with("::") {
                    qualified.insert(m.as_str().to_string());
                }
                uses.insert(m.as_str().to_string());
            }
            bodies.push(ScanBody {
                path: rel.clone(),
                krate: krate.clone(),
                unit: scope_unit(path),
                reads: reads_a_version(&body),
                scoped: helpers.iter().any(|h| names_word(after, h)),
                name,
                uses,
                qualified,
            });
        }
    }
    let mut by_use: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, b) in bodies.iter().enumerate() {
        for u in &b.uses {
            by_use.entry(u.clone()).or_default().push(i);
        }
    }
    let callers = |k: usize| -> Vec<usize> {
        let callee = &bodies[k];
        by_use
            .get(&callee.name)
            .into_iter()
            .flatten()
            .copied()
            .filter(|&c| c != k)
            .filter(|&c| {
                let caller = &bodies[c];
                caller.krate == callee.krate
                    || caller.qualified.contains(&callee.name)
                    || imports
                        .get(&caller.path)
                        .is_some_and(|i| i.contains(&callee.name))
            })
            .collect()
    };
    let mut unscoped = BTreeSet::new();
    let mut reading = 0;
    let mut bare = Vec::new();
    let mut matched: BTreeSet<(String, String)> = BTreeSet::new();
    for (k, body) in bodies.iter().enumerate() {
        if body.unit.is_none() || !body.reads {
            continue;
        }
        reading += 1;
        if in_scope(k, &bodies, &callers, &mut Vec::new(), &mut unscoped) {
            continue;
        }
        match allowed
            .iter()
            .find(|(suffix, name, _)| body.path.ends_with(suffix) && body.name == *name)
        {
            Some((suffix, name, _)) => {
                matched.insert((suffix.to_string(), name.to_string()));
            }
            None => bare.push((body.path.clone(), body.name.clone())),
        }
    }
    let stale = allowed
        .iter()
        .map(|(suffix, name, _)| (suffix.to_string(), name.to_string()))
        .filter(|entry| !matched.contains(entry))
        .collect();
    ScopeScan {
        bare,
        stale,
        reading,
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
    for helper in SCOPE_HELPERS {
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
         each crate's reads ({}), or list the body with its reason: {:#?}",
        SCOPE_HELPERS
            .iter()
            .chain(SCOPE_WRAPPERS)
            .copied()
            .collect::<Vec<_>>()
            .join(", "),
        scan.bare
    );
    assert!(
        scan.stale.is_empty(),
        "these listed bodies run in a crate scope or read no version; remove them: {:?}",
        scan.stale
    );
    assert_eq!(scan.reading, VERSION_READING_BODIES, "the population moved");
}

/// The body scan reads both ways: a bare read in any stage is reported
/// whatever else its file holds, and a read under a helper, under a wrapper,
/// or in a body every caller of which is scoped is not.
#[test]
fn the_body_scan_tells_a_scoped_read_from_a_bare_one() {
    use crate::test_helpers::test_sources::function_bodies;
    const PROBE: &str = "pub fn probe_bare(ctx: &anodizer_core::context::Context) -> String { ctx.render_template(\"{{ .Version }}\").unwrap_or_default() }\n";
    let scan = |files: &[(&str, &str)], allowed: &[(&str, &str, &str)]| {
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
    let listed = [("stage-x/src/lib.rs", "probe_bare", "why")];
    let probe = scan(&[("stage-x/src/lib.rs", PROBE)], &listed);
    assert!(probe.bare.is_empty() && probe.stale.is_empty());
    let gone = scan(&[("stage-x/src/lib.rs", "fn f() {}\n")], &listed);
    assert_eq!(gone.stale, vec![bare("stage-x/src/lib.rs", "probe_bare")]);

    // Only the stages and the release command are read.
    assert_eq!(scan(&[("core/src/x.rs", PROBE)], &[]).reading, 0);
    let unit = |p: &str| scope_unit(std::path::Path::new(p));
    assert_eq!(
        unit("/w/crates/stage-publish/src/npm/publish.rs").as_deref(),
        Some("stage-publish/npm")
    );
    assert_eq!(
        unit("/w/crates/cli/src/commands/release/run.rs").as_deref(),
        Some("cli/release")
    );
    assert_eq!(unit("/w/crates/core/src/context/mod.rs"), None);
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
        for_each_publish_pass(&mut ctx, |ctx| {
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
    });
    assert!(publish_pass_crates(&ctx).is_empty(), "inside a pass");
}
