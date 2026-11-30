//! A crate's `before` / `after` hook lanes fire where the root lanes fire.
//! A `before` lane fires on every build invocation (each rebuild of the
//! determinism harness, a split shard, the merge); the `after` lanes fire
//! once per release, on the run that runs github-release, after the custom
//! publishers. The table is "Where each lane runs" on
//! `docs/site/content/docs/general/hooks.md`.
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

#[macro_use]
mod common;

use anodizer_core::test_helpers::shell_script::HookShell;
use common::{case_label, host_triple, run_git, tool_on_path, walk_files};
use std::path::Path;

/// The three ways a project can be laid out.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    /// One crate at the repository root, tagged `v0.1.0`.
    Single,
    /// Two crates sharing `[workspace.package].version` and the `v0.1.0` tag.
    Lockstep,
    /// Two crates tagged on their own families, `a-v0.1.0` and `b-v0.1.0`.
    PerCrate,
}

const MODES: [Mode; 3] = [Mode::Single, Mode::Lockstep, Mode::PerCrate];

impl Mode {
    fn crates(self) -> &'static [&'static str] {
        match self {
            Mode::Single => &["a"],
            Mode::Lockstep | Mode::PerCrate => &["a", "b"],
        }
    }

    /// The tag a crate's hooks render.
    fn tag(self, name: &str) -> String {
        match self {
            Mode::PerCrate => format!("{name}-v0.1.0"),
            Mode::Single | Mode::Lockstep => "v0.1.0".to_string(),
        }
    }
}

/// Each config mode under its case label.
fn modes() -> Vec<(String, Mode)> {
    MODES.iter().map(|&m| (case_label(&[&m]), m)).collect()
}

/// The two-crate modes under their case labels.
fn paired_modes() -> Vec<(String, Mode)> {
    [Mode::Lockstep, Mode::PerCrate]
        .iter()
        .map(|&m| (case_label(&[&m]), m))
        .collect()
}

/// Each layout where only `b` has a GitHub release, in each two-crate mode.
fn layouts_releasing_b() -> Vec<(String, (Layout, Mode))> {
    [Layout::ReleaseOnB, Layout::GroupReleaseOnB]
        .iter()
        .flat_map(|&layout| {
            [Mode::Lockstep, Mode::PerCrate]
                .map(|mode| (case_label(&[&layout, &mode]), (layout, mode)))
        })
        .collect()
}

/// A YAML single-quoted scalar of `text`.
fn yaml_quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// A hook that appends `<lane> [<CrateName>] <Version> <Tag>` to `log`.
fn lane_hook(lane: &str, log: &Path) -> String {
    yaml_quoted(&HookShell::on_this_host().append_line(
        &format!(
            "{lane} [{{{{ CrateName | default(value='-') }}}}] {{{{ Version }}}} {{{{ Tag }}}}"
        ),
        log,
    ))
}

/// A Cargo package `lane-<name>` at `dir` with the given `version` value.
fn package(dir: &Path, name: &str, version: &str) {
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("Cargo.toml"),
        format!(
            "[package]\nname = \"lane-{name}\"\nversion = {version}\nedition = \"2021\"\n\n[[bin]]\nname = \"lane-{name}\"\npath = \"src/main.rs\"\n"
        ),
    )
    .unwrap();
    std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
}

/// How [`repo_laid_out`] declares the crates and their GitHub releases.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Layout {
    /// A top-level `crates:` list with no `release:` block.
    NoRelease,
    /// A top-level `crates:` list, each crate with a `release:` block.
    Release,
    /// Each crate in a `workspaces:` group of its own (`wa` holds `a`, `wb`
    /// holds `b`), each with a `release:` block; `wa` lists `release` in its
    /// `skip:`.
    WorkspaceSkipsRelease,
    /// A top-level `crates:` list where only `b` has a `release:` block.
    ReleaseOnB,
    /// One `workspaces:` group `w` holding both crates, only `b` with a
    /// `release:` block.
    GroupReleaseOnB,
    /// One `workspaces:` group `w` holding both crates, neither with a
    /// `release:` block.
    GroupNoRelease,
}

impl Layout {
    fn releases(self, name: &str) -> bool {
        match self {
            Layout::NoRelease | Layout::GroupNoRelease => false,
            Layout::Release | Layout::WorkspaceSkipsRelease => true,
            Layout::ReleaseOnB | Layout::GroupReleaseOnB => name == "b",
        }
    }
}

/// [`repo_laid_out`] with crates that have no GitHub release.
fn repo(mode: Mode, dir: &Path, log: &Path, failing_after: Option<&str>, extra: &str) {
    repo_laid_out(mode, dir, log, failing_after, extra, Layout::NoRelease);
}

/// A repository laid out as `mode`, tagged at HEAD, whose root and crate
/// lanes append to `log`. `failing_after` names a crate whose `after` lane
/// fails after its line is written; `extra` is appended to the config.
fn repo_laid_out(
    mode: Mode,
    dir: &Path,
    log: &Path,
    failing_after: Option<&str>,
    extra: &str,
    layout: Layout,
) {
    std::fs::create_dir_all(dir).unwrap();
    let workspace = match mode {
        Mode::Single => {
            package(dir, "a", "\"0.1.0\"");
            let manifest = std::fs::read_to_string(dir.join("Cargo.toml")).unwrap();
            std::fs::write(dir.join("Cargo.toml"), format!("{manifest}\n[workspace]\n")).unwrap();
            None
        }
        Mode::Lockstep => Some(
            "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\nresolver = \"2\"\n[workspace.package]\nversion = \"0.1.0\"\n",
        ),
        Mode::PerCrate => {
            Some("[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\nresolver = \"2\"\n")
        }
    };
    if let Some(workspace) = workspace {
        std::fs::write(dir.join("Cargo.toml"), workspace).unwrap();
        let version = if mode == Mode::Lockstep {
            "{ workspace = true }"
        } else {
            "\"0.1.0\""
        };
        for name in mode.crates() {
            package(&dir.join("crates").join(name), name, version);
        }
    }
    let host = host_triple();
    let shell = HookShell::on_this_host();
    let mut yaml = format!(
        "project_name: lanes\nbefore:\n  hooks: [{}]\nafter:\n  hooks: [{}]\n{}",
        lane_hook("root-before", log),
        lane_hook("root-after", log),
        match layout {
            Layout::WorkspaceSkipsRelease => "workspaces:\n",
            Layout::GroupReleaseOnB | Layout::GroupNoRelease => {
                "workspaces:\n  - name: w\n    crates:\n"
            }
            _ => "crates:\n",
        }
    );
    for name in mode.crates() {
        let path = if mode == Mode::Single {
            ".".to_string()
        } else {
            format!("crates/{name}")
        };
        let tag_template = if mode == Mode::PerCrate {
            format!("{name}-v{{{{ Version }}}}")
        } else {
            "v{{ Version }}".to_string()
        };
        let mut after = lane_hook("crate-after", log);
        if failing_after == Some(*name) {
            after = format!("{after}, {}", yaml_quoted(&shell.fail("")));
        }
        let release = if layout.releases(name) {
            "  release:\n    github: { owner: o, name: lanes }\n".to_string()
        } else {
            String::new()
        };
        let entry = format!(
            "- name: {name}\n  path: {path}\n  tag_template: \"{tag_template}\"\n  builds:\n    - id: {name}\n      binary: lane-{name}\n      targets: [\"{host}\"]\n  archives:\n    - id: {name}\n  before:\n    hooks: [{}]\n  after:\n    hooks: [{after}]\n{release}",
            lane_hook("crate-before", log),
        );
        let indent = match layout {
            Layout::WorkspaceSkipsRelease => {
                let skip = if *name == "a" {
                    "    skip: [release]\n"
                } else {
                    ""
                };
                yaml.push_str(&format!("  - name: w{name}\n{skip}    crates:\n"));
                "      "
            }
            Layout::GroupReleaseOnB | Layout::GroupNoRelease => "      ",
            _ => "  ",
        };
        for line in entry.lines() {
            yaml.push_str(&format!("{indent}{line}\n"));
        }
    }
    yaml.push_str(extra);
    std::fs::write(dir.join(".anodizer.yaml"), yaml).unwrap();
    std::fs::write(dir.join(".gitignore"), "target\ndist\nCargo.lock\n").unwrap();
    run_git(dir, &["init", "-q", "-b", "master"]);
    run_git(dir, &["config", "user.email", "test@test.com"]);
    run_git(dir, &["config", "user.name", "Test"]);
    run_git(dir, &["add", "-A"]);
    run_git(dir, &["commit", "-q", "-m", "init"]);
    let tags: Vec<String> = match mode {
        Mode::PerCrate => mode.crates().iter().map(|n| mode.tag(n)).collect(),
        Mode::Single | Mode::Lockstep => vec!["v0.1.0".to_string()],
    };
    for tag in tags {
        run_git(dir, &["tag", "-a", &tag, "-m", &tag]);
    }
}

/// Run anodizer in `dir`, returning whether it passed and what it printed.
fn anodizer(dir: &Path, args: &[&str]) -> (bool, String) {
    let out = anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
        .github_api_refused()
        .args(args)
        .current_dir(dir)
        .env_remove("GITHUB_TOKEN")
        .env_remove("GH_TOKEN")
        .env_remove("ANODIZER_GITHUB_TOKEN")
        .env_remove("COSIGN_KEY")
        .env_remove("GPG_PRIVATE_KEY")
        .output()
        .expect("invoke anodizer");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

/// [`anodizer`] for a run that must pass.
fn anodizer_ok(dir: &Path, args: &[&str]) -> String {
    let (ok, text) = anodizer(dir, args);
    assert!(ok, "anodizer {args:?} failed:\n{text}");
    text
}

/// One line a hook wrote.
#[derive(Debug, PartialEq)]
struct Line {
    /// `<lane> [<crate>]`.
    lane: String,
    version: String,
    tag: String,
}

/// Each line the hooks wrote since `from`.
fn lane_lines(log: &Path, from: usize) -> Vec<Line> {
    let text = anodizer_core::test_helpers::shell_script::read_output(log).unwrap_or_default();
    text.lines()
        .skip(from)
        .map(|line| {
            let mut parts = line.rsplitn(3, ' ');
            let tag = parts.next().unwrap_or_default().to_string();
            let version = parts.next().unwrap_or_default().to_string();
            let lane = parts.next().unwrap_or_default().to_string();
            assert!(!version.is_empty() && !tag.is_empty(), "{line:?}");
            Line { lane, version, tag }
        })
        .collect()
}

fn lanes(lines: &[Line]) -> Vec<&str> {
    lines.iter().map(|l| l.lane.as_str()).collect()
}

/// The lanes one build invocation fires: the root `before` lane, then each
/// crate's.
fn before_lanes(mode: Mode) -> Vec<String> {
    std::iter::once("root-before [-]".to_string())
        .chain(mode.crates().iter().map(|n| format!("crate-before [{n}]")))
        .collect()
}

/// The lanes a release fires once it has published: each crate's `after`
/// lane in crate order, then the root one.
fn after_lanes(mode: Mode) -> Vec<String> {
    mode.crates()
        .iter()
        .map(|n| format!("crate-after [{n}]"))
        .chain(std::iter::once("root-after [-]".to_string()))
        .collect()
}

/// Every crate line renders that crate's own tag.
fn assert_own_tags(mode: Mode, lines: &[Line]) {
    for line in lines {
        if let Some(name) = line
            .lane
            .strip_prefix("crate-")
            .and_then(|rest| rest.split_once(" ["))
            .map(|(_, crate_part)| crate_part.trim_end_matches(']'))
        {
            assert_eq!(line.tag, mode.tag(name), "{mode:?}: {line:?}");
        }
    }
}

/// Copy the tree at `from` to `to`, as a CI job downloads an artifact.
fn copy_tree(from: &Path, to: &Path) {
    let _ = std::fs::remove_dir_all(to);
    for (rel, path) in walk_files(from) {
        let dest = to.join(&rel);
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::copy(&path, &dest).unwrap();
    }
}

use anodizer_core::crate_scope::{
    AFTER_LANES_HELD_PREPARE as PREPARE_LINE, AFTER_LANES_HELD_PUBLISHERS as PUBLISHERS_LINE,
    AFTER_LANES_HELD_RELEASE as SKIP_LINE, root_after_lane_held_line as root_line,
};

fn tools_present() -> bool {
    if !tool_on_path("cargo") || !tool_on_path("git") {
        eprintln!("SKIP: cargo or git missing from PATH");
        return false;
    }
    true
}

/// The after lanes a dry run previews, in the order it previews them.
fn previewed_after_lanes(out: &str) -> Vec<String> {
    out.lines()
        .filter(|l| l.contains("(dry-run) would run after hook via"))
        .filter_map(|l| {
            ["crate-after [a]", "crate-after [b]", "root-after [-]"]
                .into_iter()
                .find(|lane| l.contains(lane))
                .map(str::to_string)
        })
        .collect()
}

/// The sentence the hooks page and the release workflow page give for the
/// after lanes of a release split across legs.
const SPLIT_LEG_SENTENCE: &str = "The `after` lanes fire on the leg that publishes the GitHub \
     release. In a release split across legs, that is before any publisher a later leg runs: \
     anodizer's own release workflow fires them on its publish job, before the job that \
     publishes to npm, PyPI and crates.io.";

/// The CI flow of a project whose crates have a GitHub release, the
/// sentence both pages give for it, and what each leg does:
/// `check determinism --preserve-dist` fires the before lanes once per
/// rebuild and no after lane; the leg that runs only the hosted publishers
/// fires none and says so; the leg that publishes the GitHub release fires
/// each after lane once, in crate order (a dry run of it, since the release
/// itself would reach GitHub).
fn the_ci_flow_fires_each_before_lane_per_rebuild_and_each_after_lane_once_in_every_config_mode(
    mode: Mode,
) {
    for page in ["general/hooks.md", "general/release-workflow.md"] {
        let text = anodizer_core::test_helpers::docs_pages::read_docs_page(page).replace('\n', " ");
        assert_eq!(
            text.matches(SPLIT_LEG_SENTENCE).count(),
            1,
            "{page} states it once"
        );
    }
    if !tools_present() {
        return;
    }
    let host = host_triple();
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().join("repo");
    let log = tmp.path().join("lanes.log");
    repo_laid_out(mode, &dir, &log, None, "", Layout::Release);
    let preserved = tmp.path().join("preserved");
    anodizer_ok(
        &dir,
        &[
            "check",
            "determinism",
            "--runs",
            "2",
            "--stages",
            "build,archive",
            "--targets",
            &host,
            "--preserve-dist",
            preserved.to_str().unwrap(),
        ],
    );
    let rebuilds = lane_lines(&log, 0);
    let mut expected = before_lanes(mode);
    expected.extend(before_lanes(mode));
    assert_eq!(lanes(&rebuilds), expected, "{mode:?}: two rebuilds");
    assert_own_tags(mode, &rebuilds);

    copy_tree(&preserved, &dir.join("dist"));
    let hosted = anodizer_ok(
        &dir,
        &[
            "release",
            "--publish-only",
            "--publishers",
            "npm,pypi,cargo",
            "--skip=preflight,verify-release",
        ],
    );
    assert_eq!(
        lane_lines(&log, rebuilds.len()),
        [],
        "{mode:?}: the hosted leg"
    );
    assert!(hosted.contains(SKIP_LINE), "{mode:?}:\n{hosted}");

    copy_tree(&preserved, &dir.join("dist"));
    let publish = anodizer_ok(
        &dir,
        &[
            "release",
            "--publish-only",
            "--dry-run",
            "--skip=preflight,announce,verify-release,npm,pypi,cargo",
        ],
    );
    assert_eq!(
        previewed_after_lanes(&publish),
        after_lanes(mode),
        "{mode:?}:\n{publish}"
    );
    assert!(!publish.contains(SKIP_LINE), "{mode:?}:\n{publish}");
}

case_tests!(the_ci_flow_fires_each_before_lane_per_rebuild_and_each_after_lane_once_in_every_config_mode:
    modes => the_ci_flow_fires_each_before_lane_per_rebuild_and_each_after_lane_once_in_every_config_mode
    { single, lockstep, per_crate });

/// A project with no GitHub release has no leg that publishes one. Split
/// across a main leg and a `--publishers` leg, it fires the after lanes
/// once, in crate order, on the main leg; the `--publishers` leg fires none
/// and says so. A second run of the main leg on the same dist fires them
/// again.
fn a_project_without_a_github_release_split_across_legs_fires_the_after_lanes_once_in_every_config_mode(
    mode: Mode,
) {
    if !tools_present() {
        return;
    }
    let host = host_triple();
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().join("repo");
    let log = tmp.path().join("lanes.log");
    repo(mode, &dir, &log, None, "");
    let preserved = tmp.path().join("preserved");
    preserve_as_ci_does(mode, &dir, &preserved, &host);
    let mut seen = lane_lines(&log, 0).len();
    let main_leg = [
        "release",
        "--publish-only",
        "--skip=preflight,announce,verify-release,npm,pypi,cargo",
    ];
    let publishers_leg = [
        "release",
        "--publish-only",
        "--publishers",
        "npm,pypi,cargo",
        "--skip=preflight,verify-release",
    ];
    let mut all_legs = Vec::new();
    for (leg, fires) in [
        (&main_leg[..], true),
        (&publishers_leg[..], false),
        (&main_leg[..], true),
    ] {
        copy_tree(&preserved, &dir.join("dist"));
        let out = anodizer_ok(&dir, leg);
        let fired = lane_lines(&log, seen);
        if fires {
            assert_eq!(
                lanes(&fired),
                after_lanes(mode),
                "{mode:?} {leg:?}: {fired:?}"
            );
            assert!(
                fired.iter().all(|l| l.version == "0.1.0"),
                "{mode:?}: {fired:?}"
            );
            assert_own_tags(mode, &fired);
            assert!(
                !out.contains("skipped after hooks"),
                "{mode:?} {leg:?}:\n{out}"
            );
        } else {
            assert_eq!(lanes(&fired), Vec::<&str>::new(), "{mode:?} {leg:?}");
            assert_eq!(
                out.matches(PUBLISHERS_LINE).count(),
                1,
                "{mode:?} {leg:?}:\n{out}"
            );
            assert!(!out.contains(SKIP_LINE), "{mode:?} {leg:?}:\n{out}");
        }
        seen += fired.len();
        all_legs.extend(fired);
    }
    assert_eq!(
        lanes(&all_legs[..after_lanes(mode).len()]),
        after_lanes(mode),
        "{mode:?}: the main leg and the --publishers leg fire each after lane once"
    );
    assert_eq!(all_legs.len(), 2 * after_lanes(mode).len(), "{mode:?}");
}

case_tests!(a_project_without_a_github_release_split_across_legs_fires_the_after_lanes_once_in_every_config_mode:
    modes => a_project_without_a_github_release_split_across_legs_fires_the_after_lanes_once_in_every_config_mode
    { single, lockstep, per_crate });

/// `--prepare` builds and stops before github-release, so for crates with a
/// GitHub release it fires the before lanes and no after lane, and the
/// `release --publish-only` run of the dist it leaves fires them (a dry run
/// of it, since the release itself would reach GitHub). A project with no
/// GitHub release fires no after lane on the prepare run either: the
/// publish-only run of its dist fires them, once.
fn a_prepared_dist_fires_its_after_lanes_on_the_publish_run_in_every_config_mode(mode: Mode) {
    if !tools_present() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().join("repo");
    let log = tmp.path().join("lanes.log");
    repo_laid_out(mode, &dir, &log, None, "", Layout::Release);
    let prepared = anodizer_ok(&dir, &["release", "--prepare", "--skip=preflight"]);
    let prepare = lane_lines(&log, 0);
    assert_eq!(lanes(&prepare), before_lanes(mode), "{mode:?}: {prepare:?}");
    assert_eq!(
        prepared.matches(PREPARE_LINE).count(),
        1,
        "{mode:?}:\n{prepared}"
    );
    assert!(!prepared.contains(SKIP_LINE), "{mode:?}:\n{prepared}");
    assert!(dir.join("dist/context.json").is_file(), "{mode:?}");

    let publish = anodizer_ok(
        &dir,
        &[
            "release",
            "--publish-only",
            "--dry-run",
            "--skip=preflight,announce,verify-release",
        ],
    );
    assert_eq!(
        previewed_after_lanes(&publish),
        after_lanes(mode),
        "{mode:?}:\n{publish}"
    );

    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().join("repo");
    let log = tmp.path().join("lanes.log");
    repo(mode, &dir, &log, None, "");
    let prepared = anodizer_ok(&dir, &["release", "--prepare", "--skip=preflight"]);
    let prepare = lane_lines(&log, 0);
    assert_eq!(lanes(&prepare), before_lanes(mode), "{mode:?}: {prepare:?}");
    assert_eq!(
        prepared.matches(PREPARE_LINE).count(),
        1,
        "{mode:?}:\n{prepared}"
    );
    let publish = anodizer_ok(
        &dir,
        &[
            "release",
            "--publish-only",
            "--skip=preflight,announce,verify-release,npm,pypi,cargo",
        ],
    );
    let fired = lane_lines(&log, prepare.len());
    assert_eq!(lanes(&fired), after_lanes(mode), "{mode:?}:\n{publish}");
    assert_own_tags(mode, &fired);
    assert!(
        !publish.contains("skipped after hooks"),
        "{mode:?}:\n{publish}"
    );
}

case_tests!(a_prepared_dist_fires_its_after_lanes_on_the_publish_run_in_every_config_mode:
    modes => a_prepared_dist_fires_its_after_lanes_on_the_publish_run_in_every_config_mode
    { single, lockstep, per_crate });

/// A run fires its after lanes at its end when no crate it carries has a
/// GitHub release that any run would publish: a workspace whose `skip:`
/// lists `release`, and a project with no `release:` block that runs
/// `--skip=release` or `--skip=github-release` every time. A run that
/// leaves out github-release while one of its crates has a release (`wb`'s
/// `b`) fires none and says so. On a lockstep tag `--workspace wa` carries
/// only part of the tag `wb`'s `b` owns, so it fires `a`'s after lane and
/// leaves the root lane to the run that carries `b`, naming it.
fn a_run_no_other_leg_follows_fires_the_after_lanes_in_every_config_mode(mode: Mode) {
    if !tools_present() {
        return;
    }
    let skip = "--skip=preflight,announce,verify-release";
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().join("repo");
    let log = tmp.path().join("lanes.log");
    repo_laid_out(mode, &dir, &log, None, "", Layout::WorkspaceSkipsRelease);
    let out = anodizer_ok(&dir, &["release", "--workspace", "wa", skip]);
    let fired = lane_lines(&log, 0);
    let mut expected = vec!["root-before [-]", "crate-before [a]", "crate-after [a]"];
    if mode != Mode::Lockstep {
        expected.push("root-after [-]");
    }
    assert_eq!(
        lanes(&fired),
        expected,
        "{mode:?} --workspace wa: {fired:?}\n{out}"
    );
    assert!(!out.contains(SKIP_LINE), "{mode:?}:\n{out}");
    assert_eq!(
        out.matches(&root_line("b")).count(),
        usize::from(mode == Mode::Lockstep),
        "{mode:?} --workspace wa:\n{out}"
    );
    // The workspace whose `skip:` lists `release`, split across a
    // `--publishers` leg and a `--prepare` run: neither fires an after
    // lane, so the run above is the one that fires them.
    let mut seen = fired.len();
    for (held_leg, line) in [
        (&["--publishers", "cargo"][..], PUBLISHERS_LINE),
        (&["--prepare"][..], PREPARE_LINE),
    ] {
        let _ = std::fs::remove_dir_all(dir.join("dist"));
        let mut args = vec!["release", "--workspace", "wa"];
        args.extend_from_slice(held_leg);
        args.push(skip);
        let out = anodizer_ok(&dir, &args);
        let fired = lane_lines(&log, seen);
        assert_eq!(
            lanes(&fired),
            ["root-before [-]", "crate-before [a]"],
            "{mode:?} {args:?}: {fired:?}\n{out}"
        );
        assert_eq!(out.matches(line).count(), 1, "{mode:?} {args:?}:\n{out}");
        seen += fired.len();
    }
    if mode != Mode::Single {
        let _ = std::fs::remove_dir_all(dir.join("dist"));
        let out = anodizer_ok(
            &dir,
            &[
                "release",
                "--workspace",
                "wb",
                "--publishers",
                "cargo",
                skip,
            ],
        );
        let fired = lane_lines(&log, seen);
        assert_eq!(
            lanes(&fired),
            ["root-before [-]", "crate-before [b]"],
            "{mode:?} --workspace wb --publishers cargo: {fired:?}\n{out}"
        );
        assert!(out.contains(SKIP_LINE), "{mode:?}:\n{out}");
    }

    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().join("repo");
    let log = tmp.path().join("lanes.log");
    repo(mode, &dir, &log, None, "");
    let mut seen = 0;
    for left_out in ["release", "github-release"] {
        let _ = std::fs::remove_dir_all(dir.join("dist"));
        let skip = format!("--skip=preflight,announce,verify-release,{left_out}");
        let out = anodizer_ok(&dir, &["release", &skip]);
        let fired = lane_lines(&log, seen);
        let mut expected = before_lanes(mode);
        expected.extend(after_lanes(mode));
        assert_eq!(lanes(&fired), expected, "{mode:?} {skip}: {fired:?}\n{out}");
        assert_own_tags(mode, &fired);
        assert!(!out.contains(SKIP_LINE), "{mode:?}:\n{out}");
        seen += fired.len();
    }
}

case_tests!(a_run_no_other_leg_follows_fires_the_after_lanes_in_every_config_mode:
    modes => a_run_no_other_leg_follows_fires_the_after_lanes_in_every_config_mode
    { single, lockstep, per_crate });

/// `release --crate a` and `release --crate b`, where only `b` has a GitHub
/// release, are two runs of one release when the crates share a tag (a
/// lockstep pair, a `workspaces:` group): `a`'s run fires `a`'s after lane
/// and leaves the root lane to the run that carries `b`, the tag's owner,
/// which fires `b`'s and the root's (a dry run of it, since the release
/// would reach GitHub), so each lane fires once. Crates on their own tag families are two releases, and `a`'s
/// run fires the root lane of its own. A single crate cannot be split this
/// way.
fn crate_legs_of_one_release_fire_each_after_lane_once_in_every_config_mode(
    (layout, mode): (Layout, Mode),
) {
    if !tools_present() {
        return;
    }
    let skip = "--skip=preflight,announce,verify-release";
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().join("repo");
    let log = tmp.path().join("lanes.log");
    repo_laid_out(mode, &dir, &log, None, "", layout);
    let out = anodizer_ok(&dir, &["release", "--crate", "a", skip]);
    let fired = lane_lines(&log, 0);
    let mut expected = vec!["root-before [-]", "crate-before [a]", "crate-after [a]"];
    if mode == Mode::PerCrate {
        expected.push("root-after [-]");
    }
    assert_eq!(
        lanes(&fired),
        expected,
        "{layout:?} {mode:?} --crate a: {fired:?}\n{out}"
    );
    assert_own_tags(mode, &fired);
    assert_eq!(
        out.matches(&root_line("b")).count(),
        usize::from(mode == Mode::Lockstep),
        "{layout:?} {mode:?} --crate a:\n{out}"
    );
    assert!(
        !out.contains("skipped after hooks"),
        "{layout:?} {mode:?}:\n{out}"
    );

    let _ = std::fs::remove_dir_all(dir.join("dist"));
    let out = anodizer_ok(&dir, &["release", "--crate", "b", "--dry-run", skip]);
    assert_eq!(
        previewed_after_lanes(&out),
        ["crate-after [b]", "root-after [-]"],
        "{layout:?} {mode:?} --crate b:\n{out}"
    );
    assert!(
        !out.contains("skipped root after hooks"),
        "{layout:?} {mode:?}:\n{out}"
    );
}

case_tests!(crate_legs_of_one_release_fire_each_after_lane_once_in_every_config_mode:
    layouts_releasing_b => crate_legs_of_one_release_fire_each_after_lane_once_in_every_config_mode
    { release_on_b_lockstep, release_on_b_per_crate, group_release_on_b_lockstep, group_release_on_b_per_crate });

/// The root after lane fires once per tag, on the run that carries the
/// tag's owner (the crate with the GitHub release), in a lockstep pair and
/// a `workspaces:` group sharing one tag; crates on tags of their own each
/// fire it on their own run:
///
/// - `release --snapshot --crate a` fires `a`'s after lane and leaves the
///   root lane to the run that carries `b`;
/// - `release --all` selects every crate under a changed crate's tag, so a
///   change under `a` alone fires `b`'s after lane and the root lane too;
/// - the publish run of a `release --crate a --prepare` dist selects every
///   crate, so it publishes `b`'s release, though `b` built nothing into
///   the dist, and fires the root lane;
/// - with no `release:` block the tag has no owner, so `--crate b` (run
///   first, as a project releasing only `b` does), `--crate a` and the
///   publish run of a `--crate b --prepare` dist each fire the root lane.
fn the_root_after_lane_fires_once_per_tag_on_the_run_that_carries_its_owner_in_every_config_mode(
    (layout, mode): (Layout, Mode),
) {
    if !tools_present() {
        return;
    }
    let skip = "--skip=preflight,announce,verify-release";
    if layout.releases("b") {
        let shared = mode == Mode::Lockstep;
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("repo");
        let log = tmp.path().join("lanes.log");
        repo_laid_out(mode, &dir, &log, None, "", layout);

        let out = anodizer_ok(&dir, &["release", "--snapshot", "--crate", "a", skip]);
        let fired = lane_lines(&log, 0);
        let after: Vec<&str> = lanes(&fired)
            .into_iter()
            .filter(|l| l.contains("after"))
            .collect();
        let mut expected = vec!["crate-after [a]"];
        if !shared {
            expected.push("root-after [-]");
        }
        assert_eq!(
            after, expected,
            "{layout:?} {mode:?} --snapshot --crate a:\n{out}"
        );
        assert_eq!(
            out.matches(&root_line("b")).count(),
            usize::from(shared),
            "{layout:?} {mode:?} --snapshot --crate a:\n{out}"
        );

        let _ = std::fs::remove_dir_all(dir.join("dist"));
        let prepared = anodizer_ok(&dir, &["release", "--crate", "a", "--prepare", skip]);
        assert!(
            prepared.contains(PREPARE_LINE),
            "{layout:?} {mode:?}:\n{prepared}"
        );
        let published = anodizer_ok(&dir, &["release", "--publish-only", "--dry-run", skip]);
        assert_eq!(
            previewed_after_lanes(&published),
            ["crate-after [a]", "root-after [-]"],
            "{layout:?} {mode:?} the publish run of the --crate a dist publishes b's release:\n{published}"
        );
        assert!(
            !published.contains("skipped root after hooks"),
            "{layout:?} {mode:?}:\n{published}"
        );

        let _ = std::fs::remove_dir_all(dir.join("dist"));
        std::fs::write(
            dir.join("crates/a/src/main.rs"),
            "fn main() { let _ = 1; }\n",
        )
        .unwrap();
        run_git(&dir, &["commit", "-qam", "fix: a"]);
        let out = anodizer_ok(&dir, &["release", "--all", "--dry-run", skip]);
        let expected: &[&str] = if shared {
            &["crate-after [a]", "crate-after [b]", "root-after [-]"]
        } else {
            &["crate-after [a]", "root-after [-]"]
        };
        assert_eq!(
            previewed_after_lanes(&out),
            expected,
            "{layout:?} {mode:?} --all after a change under a:\n{out}"
        );
        assert!(
            !out.contains("skipped root after hooks"),
            "{layout:?} {mode:?}:\n{out}"
        );
    } else {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("repo");
        let log = tmp.path().join("lanes.log");
        repo_laid_out(mode, &dir, &log, None, "", layout);
        let mut seen = 0;
        // `b` first: a project that only ever runs `--crate b` still fires
        // the root lane.
        for name in ["b", "a"] {
            let _ = std::fs::remove_dir_all(dir.join("dist"));
            let out = anodizer_ok(&dir, &["release", "--crate", name, skip]);
            let fired = lane_lines(&log, seen);
            let after: Vec<&str> = lanes(&fired)
                .into_iter()
                .filter(|l| l.contains("after"))
                .collect();
            let own = format!("crate-after [{name}]");
            assert_eq!(
                after,
                [own.as_str(), "root-after [-]"],
                "{layout:?} {mode:?} no release, --crate {name}:\n{out}"
            );
            assert!(
                !out.contains("skipped root after hooks"),
                "{layout:?} {mode:?} no release, --crate {name}:\n{out}"
            );
            seen += fired.len();
        }
        let _ = std::fs::remove_dir_all(dir.join("dist"));
        let quiet = format!("{skip},after");
        let out = anodizer_ok(&dir, &["release", "--crate", "a", &quiet]);
        let fired = lane_lines(&log, seen);
        assert!(
            lanes(&fired).iter().all(|l| !l.contains("after")),
            "{layout:?} {mode:?} the remedy hooks.md names, --skip=after: {fired:?}\n{out}"
        );

        let _ = std::fs::remove_dir_all(dir.join("dist"));
        anodizer_ok(&dir, &["release", "--crate", "b", "--prepare", skip]);
        seen = lane_lines(&log, 0).len();
        let out = anodizer_ok(
            &dir,
            &[
                "release",
                "--publish-only",
                "--skip=preflight,announce,verify-release,npm,pypi,cargo",
            ],
        );
        let fired = lane_lines(&log, seen);
        assert_eq!(
            lanes(&fired),
            ["crate-after [b]", "root-after [-]"],
            "{layout:?} {mode:?} no release, the publish run of the --crate b dist:\n{out}"
        );
        assert!(
            !out.contains("skipped root after hooks"),
            "{layout:?} {mode:?} no release, the publish run of the --crate b dist:\n{out}"
        );
    }
}

/// The layouts where only `b` has a release in each two-crate mode, and the
/// layouts with no release in a lockstep pair, per-crate tags and a group.
fn root_lane_cases() -> Vec<(String, (Layout, Mode))> {
    let mut cases = layouts_releasing_b();
    cases.extend(
        [
            (Layout::NoRelease, Mode::Lockstep),
            (Layout::NoRelease, Mode::PerCrate),
            (Layout::GroupNoRelease, Mode::Lockstep),
        ]
        .map(|(layout, mode)| (case_label(&[&layout, &mode]), (layout, mode))),
    );
    cases
}

case_tests!(the_root_after_lane_fires_once_per_tag_on_the_run_that_carries_its_owner_in_every_config_mode:
    root_lane_cases => the_root_after_lane_fires_once_per_tag_on_the_run_that_carries_its_owner_in_every_config_mode
    { release_on_b_lockstep, release_on_b_per_crate, group_release_on_b_lockstep, group_release_on_b_per_crate,
      no_release_lockstep, no_release_per_crate, group_no_release_lockstep });

/// A top-level `release:` block is folded into every crate's release at
/// config load, so a project whose crates carry no `release:` block of
/// their own creates each tag's GitHub release, `--draft` reaches every
/// crate's block, and the after lanes wait for the run that runs
/// github-release; a top-level `crates:` list in each mode and a
/// `workspaces:` group whose `b` writes a block of its own.
fn a_top_level_release_block_is_every_crates_release_in_every_config_mode(
    (layout, mode): (Layout, Mode),
) {
    if !tools_present() {
        return;
    }
    let skip = "--skip=preflight,announce,verify-release";
    let top = "release:\n  github: { owner: o, name: lanes }\n";
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().join("repo");
    let log = tmp.path().join("lanes.log");
    repo_laid_out(mode, &dir, &log, None, top, layout);
    for (flags, draft) in [(&["--draft"][..], "draft=true"), (&[][..], "draft=false")] {
        let _ = std::fs::remove_dir_all(dir.join("dist"));
        let mut args = vec!["release", "--dry-run", skip];
        args.extend_from_slice(flags);
        let out = anodizer_ok(&dir, &args);
        let created: Vec<&str> = out
            .lines()
            .filter(|l| l.contains("(dry-run) would create GitHub Release"))
            .collect();
        let tags = match mode {
            Mode::PerCrate => 2,
            Mode::Single | Mode::Lockstep => 1,
        };
        assert_eq!(created.len(), tags, "{mode:?} {layout:?} {flags:?}:\n{out}");
        assert!(
            created.iter().all(|l| l.contains(draft)),
            "{mode:?} {layout:?} {flags:?}:\n{out}"
        );
    }
    let _ = std::fs::remove_dir_all(dir.join("dist"));
    let out = anodizer_ok(&dir, &["release", "--publishers", "cargo", skip]);
    assert_eq!(
        out.matches(SKIP_LINE).count(),
        1,
        "{mode:?} {layout:?}:\n{out}"
    );
}

/// A top-level `crates:` list with no `release:` block in each mode, and a
/// `workspaces:` group whose `b` writes a block of its own.
fn top_level_release_cases() -> Vec<(String, (Layout, Mode))> {
    MODES
        .iter()
        .map(|&m| (Layout::NoRelease, m))
        .chain([(Layout::GroupReleaseOnB, Mode::Lockstep)])
        .map(|(layout, mode)| (case_label(&[&layout, &mode]), (layout, mode)))
        .collect()
}

case_tests!(a_top_level_release_block_is_every_crates_release_in_every_config_mode:
    top_level_release_cases => a_top_level_release_block_is_every_crates_release_in_every_config_mode
    { no_release_single, no_release_lockstep, no_release_per_crate, group_release_on_b_lockstep });

/// Every release run lists the release remote's tags. A remote that lists
/// adds no line; when the remote cannot be listed, a real release warns once at the default level; a
/// snapshot, a dry run, a nightly and a dry `--all` (which lists the
/// remote for change detection) say so only under `-v`, so an offline
/// machine adds no warning line to them.
fn an_unlistable_remote_warns_only_on_a_real_release_in_every_config_mode(mode: Mode) {
    if !tools_present() {
        return;
    }
    const UNREADABLE: &str = "could not list tags on remote 'origin'";
    let skip = "--skip=preflight,announce,verify-release";
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().join("repo");
    let log = tmp.path().join("lanes.log");
    repo_laid_out(mode, &dir, &log, None, "", Layout::NoRelease);
    let listed = tmp.path().join("listed.git");
    run_git(
        tmp.path(),
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "master",
            listed.to_str().unwrap(),
        ],
    );
    run_git(&dir, &["remote", "add", "origin", listed.to_str().unwrap()]);
    run_git(&dir, &["push", "-q", "origin", "HEAD:master", "--tags"]);
    let out = anodizer_ok(&dir, &["release", skip, "-v"]);
    assert!(!out.contains(UNREADABLE), "{mode:?} listed:\n{out}");
    let _ = std::fs::remove_dir_all(dir.join("dist"));

    let gone = tmp.path().join("gone.git");
    run_git(
        &dir,
        &["remote", "set-url", "origin", gone.to_str().unwrap()],
    );

    let out = anodizer_ok(&dir, &["release", skip]);
    let warned: Vec<&str> = out.lines().filter(|l| l.contains(UNREADABLE)).collect();
    assert_eq!(warned.len(), 1, "{mode:?} release:\n{out}");
    assert!(
        warned[0].trim_start().starts_with("Warning "),
        "{mode:?} release:\n{out}"
    );

    for rehearsal in [
        &["release", "--snapshot", skip][..],
        &["release", "--dry-run", skip],
        &["release", "--nightly", "--dry-run", skip],
        &["release", "--all", "--dry-run", skip],
    ] {
        let _ = std::fs::remove_dir_all(dir.join("dist"));
        let out = anodizer_ok(&dir, rehearsal);
        assert!(!out.contains(UNREADABLE), "{mode:?} {rehearsal:?}:\n{out}");
        let _ = std::fs::remove_dir_all(dir.join("dist"));
        let mut verbose = rehearsal.to_vec();
        verbose.push("-v");
        let out = anodizer_ok(&dir, &verbose);
        assert!(
            out.lines()
                .any(|l| l.contains(UNREADABLE) && !l.trim_start().starts_with("Warning ")),
            "{mode:?} {verbose:?}:\n{out}"
        );
    }
}

case_tests!(an_unlistable_remote_warns_only_on_a_real_release_in_every_config_mode:
    modes => an_unlistable_remote_warns_only_on_a_real_release_in_every_config_mode
    { single, lockstep, per_crate });

/// A custom publisher that fails ends the release before any after lane,
/// crate or root, in a full release.
fn a_failing_custom_publisher_fires_no_after_lane_in_every_config_mode(mode: Mode) {
    if !tools_present() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().join("repo");
    let log = tmp.path().join("lanes.log");
    repo(
        mode,
        &dir,
        &log,
        None,
        "publishers:\n  - name: failing\n    cmd: git not-a-git-command\n",
    );
    let (ok, text) = anodizer(
        &dir,
        &["release", "--skip=preflight,announce,verify-release"],
    );
    assert!(!ok, "{mode:?}: the publisher fails the release:\n{text}");
    let lines = lane_lines(&log, 0);
    assert_eq!(
        lanes(&lines),
        before_lanes(mode),
        "{mode:?}: {lines:?}\n{text}"
    );
}

case_tests!(a_failing_custom_publisher_fires_no_after_lane_in_every_config_mode:
    modes => a_failing_custom_publisher_fires_no_after_lane_in_every_config_mode
    { single, lockstep, per_crate });

/// Preserve a dist the way the CI matrix does: one harness run for a shared
/// version, one per crate (`--crate`) when the crates tag separately, each
/// under `<preserved>/<crate>/`.
fn preserve_as_ci_does(mode: Mode, dir: &Path, preserved: &Path, host: &str) {
    let shards: Vec<Option<&str>> = match mode {
        Mode::PerCrate => mode.crates().iter().map(|n| Some(*n)).collect(),
        Mode::Single | Mode::Lockstep => vec![None],
    };
    for shard in shards {
        let mut args = vec![
            "check",
            "determinism",
            "--runs",
            "2",
            "--stages",
            "build,archive",
            "--targets",
            host,
            "--preserve-dist",
            preserved.to_str().unwrap(),
        ];
        if let Some(name) = shard {
            args.extend(["--crate", name]);
        }
        anodizer_ok(dir, &args);
    }
    if mode == Mode::PerCrate {
        for name in mode.crates() {
            assert!(
                preserved.join(name).join("context.json").is_file(),
                "{mode:?}: crate {name} is preserved under its own directory"
            );
        }
    }
}

/// A publish-only run rewrites each dist's `artifacts.json` with the paths
/// it published from; a second run over the same dist reads them back in
/// place and converges, with each crate under `dist/<crate>/` when the
/// crates tag separately.
fn a_second_publish_only_over_the_same_dist_converges_in_every_config_mode(mode: Mode) {
    if !tools_present() {
        return;
    }
    let host = host_triple();
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().join("repo");
    let log = tmp.path().join("lanes.log");
    repo(mode, &dir, &log, None, "");
    let preserved = tmp.path().join("preserved");
    preserve_as_ci_does(mode, &dir, &preserved, &host);
    copy_tree(&preserved, &dir.join("dist"));
    let leg = [
        "release",
        "--publish-only",
        "--skip=preflight,announce,verify-release,npm,pypi,cargo",
    ];
    anodizer_ok(&dir, &leg);
    let seen = lane_lines(&log, 0).len();
    anodizer_ok(&dir, &leg);
    let again = lane_lines(&log, seen);
    assert_eq!(lanes(&again), after_lanes(mode), "{mode:?}: {again:?}");
    assert_own_tags(mode, &again);
}

case_tests!(a_second_publish_only_over_the_same_dist_converges_in_every_config_mode:
    modes => a_second_publish_only_over_the_same_dist_converges_in_every_config_mode
    { single, lockstep, per_crate });

/// A failing crate after hook ends neither another crate's publish nor
/// another crate's after lane: every crate publishes first, then each
/// crate's after lane runs, and the root after lane does not. The per-crate
/// case publishes a `dist/<crate>/` tree, one pass per crate, as the CI
/// matrix preserves it.
fn a_failing_crate_after_hook_stops_no_other_crate(mode: Mode) {
    if !tools_present() {
        return;
    }
    let host = host_triple();
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().join("repo");
    let log = tmp.path().join("lanes.log");
    repo(mode, &dir, &log, Some("a"), "");
    let preserved = tmp.path().join("preserved");
    preserve_as_ci_does(mode, &dir, &preserved, &host);
    let seen = lane_lines(&log, 0).len();
    copy_tree(&preserved, &dir.join("dist"));
    let (ok, text) = anodizer(
        &dir,
        &[
            "release",
            "--publish-only",
            "--skip=preflight,announce,verify-release,npm,pypi,cargo",
        ],
    );
    assert!(!ok, "{mode:?}: crate a's after hook fails the run:\n{text}");
    let lines = lane_lines(&log, seen);
    assert_eq!(
        lanes(&lines),
        ["crate-after [a]", "crate-after [b]"],
        "{mode:?}: {lines:?}\n{text}"
    );
    assert_own_tags(mode, &lines);
    let published = match mode {
        Mode::PerCrate => text.find("publishing crate 'b'"),
        Mode::Single | Mode::Lockstep => text.find("publish complete"),
    };
    let failure = text.find("crate 'a': after hook");
    assert!(
        published.is_some() && failure.is_some() && published < failure,
        "{mode:?}: every crate publishes before a's after hook fails:\n{text}"
    );
}

case_tests!(a_failing_crate_after_hook_stops_no_other_crate:
    paired_modes => a_failing_crate_after_hook_stops_no_other_crate
    { lockstep, per_crate });

/// A snapshot keeps the run's synthesized version, and a crate tagged on its
/// own family still renders its own tag; where the crates share one tag
/// every lane renders the run's. A split shard fires the before lanes;
/// its merge fires them again and then the after lanes once.
fn a_snapshot_split_and_merge_fire_the_lanes_in_each_crates_own_tag_in_every_config_mode(
    mode: Mode,
) {
    if !tools_present() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().join("repo");
    let log = tmp.path().join("lanes.log");
    repo(mode, &dir, &log, None, "");
    anodizer_ok(&dir, &["release", "--snapshot", "--split"]);
    let split = lane_lines(&log, 0);
    assert_eq!(lanes(&split), before_lanes(mode), "{mode:?}: {split:?}");
    assert_snapshot_tags(mode, &split);
    anodizer_ok(&dir, &["release", "--snapshot", "--merge"]);
    let merge = lane_lines(&log, split.len());
    let mut expected = before_lanes(mode);
    expected.extend(after_lanes(mode));
    assert_eq!(lanes(&merge), expected, "{mode:?}: {merge:?}");
    assert_snapshot_tags(mode, &merge);
}

case_tests!(a_snapshot_split_and_merge_fire_the_lanes_in_each_crates_own_tag_in_every_config_mode:
    modes => a_snapshot_split_and_merge_fire_the_lanes_in_each_crates_own_tag_in_every_config_mode
    { single, lockstep, per_crate });

fn assert_snapshot_tags(mode: Mode, lines: &[Line]) {
    if mode == Mode::PerCrate {
        assert_own_tags(mode, lines);
    } else {
        assert!(
            lines.iter().all(|l| l.tag == lines[0].tag),
            "{mode:?}: {lines:?}"
        );
    }
}

/// The hooks page quotes each line a run that holds back its after lanes
/// prints, every one on a line of its own and no other `skipped after hooks`
/// line; the binary runs above print `SKIP_LINE`, `PREPARE_LINE` and
/// `PUBLISHERS_LINE`, so each line on the page is what a run prints. The
/// root-lane line is quoted once and is `root_line("b")`, which the
/// crate-leg runs print.
#[test]
fn the_after_lane_skip_line_quoted_on_the_hooks_page_is_what_a_run_prints() {
    let page = anodizer_core::test_helpers::docs_pages::read_docs_page("general/hooks.md");
    let quoted: Vec<&str> = page
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("skipped after hooks"))
        .collect();
    assert_eq!(
        quoted,
        [PREPARE_LINE, PUBLISHERS_LINE, SKIP_LINE],
        "hooks.md quotes the three after-lane skip lines, each on a line of its own"
    );
    let root: Vec<&str> = page
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("skipped root after hooks"))
        .collect();
    assert_eq!(
        root,
        [root_line("b").as_str()],
        "hooks.md quotes the root-lane skip line once"
    );
    for sentence in [RELEASELESS_SPLIT_SENTENCE, PUBLISHERS_ONLY_SENTENCE] {
        assert_eq!(
            page.matches(sentence).count(),
            1,
            "hooks.md states once: {sentence}"
        );
    }
}

/// The hooks page's sentence on a lockstep workspace with no `release:`
/// block split into `--crate` runs, which the no-release half of
/// `the_root_after_lane_fires_once_per_tag_on_the_run_that_carries_its_owner_in_every_config_mode`
/// runs.
const RELEASELESS_SPLIT_SENTENCE: &str = "A tag with no GitHub release among its crates has no owner, so each `--crate` or `--workspace` run of it fires the root lane; to fire it once, pass `--skip=after` to every run but one.";

/// The hooks page's sentence on a project whose every leg is a
/// `--publishers` run; the `--publishers` leg and the `--skip` main leg of
/// `a_project_without_a_github_release_split_across_legs_fires_the_after_lanes_once_in_every_config_mode`
/// are its two halves.
const PUBLISHERS_ONLY_SENTENCE: &str = "A project with no `release:` block whose every leg is a `--publishers` run fires no `after` lane on any leg; run one leg with `--skip=<the other legs' publishers>` in place of `--publishers`, and that leg fires them at its end.";
