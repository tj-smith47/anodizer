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

/// A read of the release's version or tag, or a render that can read them.
const RENDERS_A_VERSION: &[&str] = &[
    "ctx.version()",
    ".get(\"Tag\")",
    ".get(\"Version\")",
    "render_template(",
    "render_url(",
];

/// The helpers that put a crate's own version variables in scope.
const SCOPE_HELPERS: &[&str] = &[
    "own_crate_scope",
    "own_crate_scope_if_tagged",
    "crate_scoped_vars",
    "crate_vars_for_tag",
    "with_own_crate_scope",
    "with_crate_scope",
    "with_published_crate_scope",
    "for_each_artifact_crate",
    "with_artifacts_crate_scope",
    "artifacts_crate_scope",
    "artifacts_crate_vars",
    "CrateScope",
    "anchor_crate_tag",
];

/// Units that render the release's variables and need no crate scope, each
/// with the reason.
const ROOT_SCOPE_UNITS: &[(&str, &str)] = &[
    (
        "stage-notarize",
        "renders the signing identity and credential fields of each config, never a version",
    ),
    ("stage-upx", "renders only each config's `enabled` gate"),
    (
        "stage-publish/dispatch",
        "compares the run's own tag with the tag its run summary recorded",
    ),
    (
        "stage-publish/dockerhub",
        "pushes a repository's description and readme, which carry no version",
    ),
    (
        "stage-publish/http_upload",
        "renders the upload credentials, which carry no version",
    ),
    (
        "stage-publish/preflight",
        "reads each crate's planned version from `planned_crate_versions` before any tag exists",
    ),
    (
        "stage-publish/publisher_preflight",
        "renders repository coordinates and tokens before the release",
    ),
    (
        "stage-publish/run_summary",
        "records the run's own tag in the run summary",
    ),
    (
        "stage-publish/util",
        "renders branches, repository coordinates and tokens, called inside each publisher's crate scope",
    ),
];

/// The number of units that render the release's variables, so a new stage
/// or publisher is counted and classified.
const VERSION_RENDERING_UNITS: usize = 57;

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

/// `None` when the unit's sources render no version, else whether one of
/// them names a scope helper.
fn scope_verdict(texts: &[String]) -> Option<bool> {
    let renders = texts
        .iter()
        .any(|t| RENDERS_A_VERSION.iter().any(|r| t.contains(r)));
    renders.then(|| {
        texts
            .iter()
            .any(|t| SCOPE_HELPERS.iter().any(|h| t.contains(h)))
    })
}

/// Every stage, publisher module and the release command that renders the
/// release's version variables names a crate-scope helper, or is listed in
/// [`ROOT_SCOPE_UNITS`] with its reason.
#[test]
fn every_unit_that_renders_a_version_names_a_crate_scope_helper_or_its_reason() {
    use crate::test_helpers::test_sources::{production_corpus, without_comments};
    let mut units: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    for source in production_corpus() {
        if let Some(unit) = scope_unit(&source.path) {
            units
                .entry(unit)
                .or_default()
                .push(without_comments(&source.text));
        }
    }
    let mut rendering = 0usize;
    let mut bare: Vec<String> = Vec::new();
    let mut stale: Vec<&str> = Vec::new();
    for (unit, texts) in &units {
        let allowed = ROOT_SCOPE_UNITS.iter().any(|(u, _)| u == unit);
        match scope_verdict(texts) {
            None => {
                if allowed {
                    stale.push(unit);
                }
            }
            Some(scoped) => {
                rendering += 1;
                if scoped && allowed {
                    stale.push(unit);
                }
                if !scoped && !allowed {
                    bare.push(unit.clone());
                }
            }
        }
    }
    assert!(
        bare.is_empty(),
        "these units render the release's variables without a crate-scope helper \
         ({}); scope each crate's renders, or list the unit with its reason: {bare:?}",
        SCOPE_HELPERS.join(", ")
    );
    assert!(
        stale.is_empty(),
        "these listed units name a scope helper or render no version; remove them: {stale:?}"
    );
    assert_eq!(rendering, VERSION_RENDERING_UNITS, "the population moved");
}

/// The unit scan reads both ways.
#[test]
fn the_unit_scan_tells_a_scoped_unit_from_a_bare_one() {
    let texts = |t: &[&str]| t.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(
        scope_verdict(&texts(&["let v = ctx.version();"])),
        Some(false)
    );
    assert_eq!(
        scope_verdict(&texts(&[
            "let v = ctx.version();",
            "let mut scope = own_crate_scope(ctx, name)?;"
        ])),
        Some(true)
    );
    assert_eq!(
        scope_verdict(&texts(&[
            "ctx.render_template(t)",
            "crate_scoped_vars(ctx, n)"
        ])),
        Some(true)
    );
    assert_eq!(scope_verdict(&texts(&["fn f() {}"])), None);
    let unit = |p: &str| scope_unit(std::path::Path::new(p));
    assert_eq!(
        unit("/w/crates/stage-publish/src/npm/publish.rs").as_deref(),
        Some("stage-publish/npm")
    );
    assert_eq!(
        unit("/w/crates/stage-publish/src/poll.rs").as_deref(),
        Some("stage-publish/poll")
    );
    assert_eq!(
        unit("/w/crates/stage-nfpm/src/run/job.rs").as_deref(),
        Some("stage-nfpm")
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
