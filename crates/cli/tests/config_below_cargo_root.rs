//! A config in a directory below its Cargo workspace root: every command reads
//! the crate `path:` values against the config's directory, finds the same
//! config from that directory without `-f`, and reads the Cargo workspace
//! cargo itself resolves.
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

#[macro_use]
mod common;
use common::*;

use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) {
    let mut all = vec!["-c", "user.name=Test", "-c", "user.email=test@example.com"];
    all.extend_from_slice(args);
    run_git(dir, &all);
}

fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.args(args).current_dir(dir);
            cmd
        },
        "git",
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn commit(dir: &Path, subject: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", subject]);
}

/// `anodizer <args>` started in `cwd`: whether it succeeded and its stdout
/// and stderr together, each `\\` read as `/`.
fn anodizer(cwd: &Path, args: &[&str]) -> (bool, String) {
    // A hosted runner sets RUNNER_TEMP, and the determinism harness then
    // rebuilds there, outside every Cargo workspace of the fixture; every
    // host runs it that way so a refusal the rebuild alone would meet is
    // never what makes the harness stop. CI workflows also set
    // CARGO_TERM_COLOR=always, and a cargo message quoted into a refusal must
    // still read as plain text there.
    let runner_temp = tempfile::tempdir().unwrap();
    let out = anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
        .args(args)
        .current_dir(cwd)
        .env("RUNNER_TEMP", runner_temp.path())
        .env("NO_COLOR", "1")
        .env("CARGO_TERM_COLOR", "always")
        .env_remove("GITHUB_TOKEN")
        .env_remove("GITHUB_ACTIONS")
        .env_remove("GITHUB_REF_NAME")
        .env_remove("ANODIZER_CURRENT_TAG")
        .env_remove("CI")
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET_DIR")
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
    .replace('\\', "/");
    assert!(
        !text.contains('\u{1b}'),
        "{args:?} printed an escape code: {text:?}"
    );
    (out.status.success(), text)
}

fn package(name: &str, version: &str) -> String {
    format!("[package]\nname = \"{name}\"\n{version}\nedition = \"2021\"\n")
}

/// `crates/.anodizer.yaml` lists `x` and `y` by paths relative to `crates/`;
/// the Cargo workspace root is the directory above. Each crate writes its own
/// version, tagged `x-v1.0.0` / `y-v1.0.0`, then one `feat` touches `x`.
fn per_crate_below_root(dir: &Path) {
    write(
        &dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/x\", \"crates/y\"]\nresolver = \"2\"\n",
    );
    for name in ["x", "y"] {
        let crate_dir = dir.join("crates").join(name);
        write(
            &crate_dir.join("Cargo.toml"),
            &package(name, "version = \"1.0.0\""),
        );
        write(&crate_dir.join("src/main.rs"), "fn main() {}\n");
    }
    write(
        &dir.join("crates/.anodizer.yaml"),
        "crates:\n  - name: x\n    path: x\n    tag_template: \"x-v{{ .Version }}\"\n  - name: y\n    path: y\n    tag_template: \"y-v{{ .Version }}\"\n",
    );
    write(&dir.join(".gitignore"), "target/\ndist/\n");
    git(dir, &["init", "-q", "-b", "master"]);
    commit(dir, "feat: init");
    git(dir, &["tag", "x-v1.0.0"]);
    git(dir, &["tag", "y-v1.0.0"]);
    write(&dir.join("crates/x/NOTE"), "x\n");
    commit(dir, "feat: x change");
}

/// Tag, bump, release and check config read `crates/.anodizer.yaml` alike:
/// from `crates/` with `-f` and without it, and from a directory outside the
/// repository with `-f`, each plans `x-v1.1.0`.
#[test]
fn a_config_below_its_cargo_root_reads_its_crate_paths_from_its_own_directory() {
    assert!(tool_on_path("git"), "this test runs git");
    let repo = TempDir::new().unwrap();
    per_crate_below_root(repo.path());
    let crates = repo.path().join("crates");
    let config = crates.join(".anodizer.yaml");
    let config = config.to_str().unwrap();
    let plain = TempDir::new().unwrap();
    for (cwd, f) in [
        (crates.as_path(), Some(".anodizer.yaml")),
        (crates.as_path(), None),
        (plain.path(), Some(config)),
    ] {
        let with = |args: &[&str]| -> Vec<String> {
            let mut all: Vec<String> = f.map(|f| vec!["-f".into(), f.into()]).unwrap_or_default();
            all.extend(args.iter().map(|a| a.to_string()));
            all
        };
        let run = |args: &[&str]| {
            let args = with(args);
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            anodizer(cwd, &refs)
        };
        let shape = format!("cwd {} -f {f:?}", cwd.display());

        let (ok, out) = run(&["tag", "--dry-run"]);
        assert!(ok, "{shape}: {out}");
        assert!(
            out.contains("would create local tag x-v1.1.0"),
            "{shape}: {out}"
        );
        assert!(out.contains("versions={\"x\":\"1.1.0\"}"), "{shape}: {out}");

        let (ok, out) = run(&["bump", "--dry-run", "--workspace"]);
        assert!(ok, "{shape}: {out}");
        let row = out
            .lines()
            .find(|l| l.trim_start().starts_with("x "))
            .unwrap_or("");
        assert!(
            row.contains("1.0.0") && row.contains("1.1.0") && row.contains("x-v1.0.0"),
            "{shape}: {out}"
        );
        let row = out
            .lines()
            .find(|l| l.trim_start().starts_with("y "))
            .unwrap_or("");
        assert!(
            row.contains("skip") && row.contains("no commits since y-v1.0.0"),
            "{shape}: {out}"
        );

        let (ok, out) = run(&["check", "config"]);
        assert!(ok && !out.contains("Warning"), "{shape}: {out}");

        let (ok, out) = run(&[
            "release",
            "--dry-run",
            "--crate",
            "x",
            "--skip=build,archive,checksum,sign,sbom,publish,announce,verify-release",
        ]);
        assert!(out.contains("x-v1.0.0"), "{shape}: {out}");
        assert!(ok, "{shape}: {out}");
        assert!(!out.contains("no anodizer config found"), "{shape}: {out}");
    }

    // The real tag commits the crate's manifest and the workspace lockfile
    // above the config's directory, and cuts the planned tag.
    let (ok, out) = anodizer(&crates, &["tag"]);
    assert!(ok, "{out}");
    assert_eq!(
        git_out(repo.path(), &["tag", "--list"]),
        "x-v1.0.0\nx-v1.1.0\ny-v1.0.0"
    );
    let changed = git_out(repo.path(), &["show", "--name-only", "--format=", "HEAD"]);
    assert!(
        changed.lines().any(|l| l == "crates/x/Cargo.toml"),
        "{changed}"
    );
    assert!(
        std::fs::read_to_string(crates.join("x/Cargo.toml"))
            .unwrap()
            .contains("version = \"1.1.0\""),
    );
    assert_eq!(git_out(repo.path(), &["status", "--porcelain"]), "");
}

/// A lockstep workspace whose config sits in `crates/`: the shared
/// `[workspace.package].version` lives in the Cargo root above, and `tag`
/// bumps it there and cuts `v1.1.0`, from `crates/` with and without `-f`.
#[test]
fn a_lockstep_config_below_its_cargo_root_bumps_the_shared_version() {
    assert!(tool_on_path("git"), "this test runs git");
    let repo = TempDir::new().unwrap();
    let dir = repo.path();
    write(
        &dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/x\", \"crates/y\"]\nresolver = \"2\"\n\n[workspace.package]\nversion = \"1.0.0\"\n",
    );
    for name in ["x", "y"] {
        let crate_dir = dir.join("crates").join(name);
        write(
            &crate_dir.join("Cargo.toml"),
            &package(name, "version.workspace = true"),
        );
        write(&crate_dir.join("src/main.rs"), "fn main() {}\n");
    }
    write(
        &dir.join("crates/.anodizer.yaml"),
        "crates:\n  - name: x\n    path: x\n  - name: y\n    path: y\n",
    );
    write(&dir.join(".gitignore"), "target/\ndist/\n");
    git(dir, &["init", "-q", "-b", "master"]);
    commit(dir, "feat: init");
    git(dir, &["tag", "v1.0.0"]);
    write(&dir.join("crates/x/NOTE"), "x\n");
    commit(dir, "feat: x change");
    let crates = dir.join("crates");

    for f in [&["-f", ".anodizer.yaml"][..], &[]] {
        let mut args = f.to_vec();
        args.extend(["tag", "--dry-run"]);
        let (ok, out) = anodizer(&crates, &args);
        assert!(ok, "{f:?}: {out}");
        assert!(out.contains("new_tag=v1.1.0"), "{f:?}: {out}");
        let mut args = f.to_vec();
        args.extend(["check", "config"]);
        let (ok, out) = anodizer(&crates, &args);
        assert!(ok && !out.contains("Warning"), "{f:?}: {out}");
    }
    let (ok, out) = anodizer(&crates, &["tag"]);
    assert!(ok, "{out}");
    assert!(
        git_out(dir, &["tag", "--list"])
            .lines()
            .any(|t| t == "v1.1.0")
    );
    assert!(
        std::fs::read_to_string(dir.join("Cargo.toml"))
            .unwrap()
            .contains("version = \"1.1.0\""),
    );
    assert_eq!(git_out(dir, &["status", "--porcelain"]), "");
}

/// A crate whose own `Cargo.toml` is the config's directory and inherits a
/// `[workspace.package].version` from the Cargo root above: `tag`, `bump`
/// and `check config` give one line naming both manifests by path, for a
/// single crate and for a lockstep pair, and monorepo.md quotes it.
fn a_crate_inheriting_a_version_above_its_config_is_refused_alike_by_tag_bump_and_check(
    lockstep: bool,
) {
    assert!(tool_on_path("git"), "this test runs git");
    let page = anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/monorepo.md");
    let repo = TempDir::new().unwrap();
    let dir = repo.path();
    let members = if lockstep {
        "[\"crates/x\", \"crates/x/y\"]"
    } else {
        "[\"crates/x\"]"
    };
    write(
        &dir.join("Cargo.toml"),
        &format!(
            "[workspace]\nmembers = {members}\nresolver = \"2\"\n\n[workspace.package]\nversion = \"1.0.0\"\n"
        ),
    );
    let x = dir.join("crates/x");
    write(
        &x.join("Cargo.toml"),
        &package("x", "version.workspace = true"),
    );
    write(&x.join("src/main.rs"), "fn main() {}\n");
    let mut config = "crates:\n  - name: x\n    path: .\n".to_string();
    if lockstep {
        write(
            &x.join("y/Cargo.toml"),
            &package("y", "version.workspace = true"),
        );
        write(&x.join("y/src/main.rs"), "fn main() {}\n");
        config.push_str("  - name: y\n    path: y\n");
    }
    write(&x.join(".anodizer.yaml"), &config);
    git(dir, &["init", "-q", "-b", "master"]);
    commit(dir, "feat: init");
    git(dir, &["tag", "v1.0.0"]);
    write(&x.join("NOTE"), "x\n");
    commit(dir, "feat: x change");

    // Run in the config's directory, the crate's own manifest is
    // `Cargo.toml` there, and the workspace manifest above it is named
    // whole.
    let outer = anodizer_core::path_util::canonicalize(dir)
        .unwrap()
        .join("Cargo.toml");
    let reason = format!(
        "Cargo.toml takes its version from [workspace.package].version (1.0.0) in {} \
             through `version.workspace = true`, so a bump of this crate alone cannot change \
             the version cargo builds; write the crate's own `version = \"1.0.0\"` in Cargo.toml",
        outer.display().to_string().replace('\\', "/")
    );
    let (ok, out) = anodizer(&x, &["tag", "--dry-run"]);
    assert!(!ok, "lockstep={lockstep}: {out}");
    assert!(
        out.contains(&format!("Error cannot tag crate 'x': {reason}")),
        "lockstep={lockstep}: {out}"
    );
    let (ok, out) = anodizer(&x, &["bump", "--dry-run", "--workspace"]);
    assert!(!ok, "lockstep={lockstep}: {out}");
    assert!(
        out.contains(&format!("Error cannot bump crate 'x': {reason}")),
        "lockstep={lockstep}: {out}"
    );
    let (ok, out) = anodizer(&x, &["check", "config"]);
    assert!(ok, "lockstep={lockstep}: {out}");
    let warning = format!("Warning cannot tag or bump crate 'x': {reason}");
    assert!(out.contains(&warning), "lockstep={lockstep}: {out}");
    let quoted: Vec<&str> = page
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("Warning "))
        .collect();
    // The page's other `Warning ` line is the untagged-crate gate's, held by
    // `the_untagged_crate_warning_quoted_in_the_monorepo_docs_is_what_the_gate_prints`.
    assert_eq!(quoted.len(), 2, "advanced/monorepo.md quotes {quoted:?}");
    let ours: Vec<&str> = quoted
        .into_iter()
        .filter(|l| l.starts_with("cannot tag or bump"))
        .collect();
    // The page writes the Cargo workspace root as /home/me/work.
    let root = outer
        .parent()
        .unwrap()
        .display()
        .to_string()
        .replace('\\', "/");
    let shown = warning["Warning ".len()..].replace(&root, "/home/me/work");
    assert_eq!(ours, [shown.as_str()]);
    assert_eq!(git_out(dir, &["tag", "--list"]), "v1.0.0");
}

/// A single crate and a lockstep pair.
fn inheriting_cases() -> Vec<(String, bool)> {
    vec![
        ("single".to_string(), false),
        ("lockstep".to_string(), true),
    ]
}

case_tests!(a_crate_inheriting_a_version_above_its_config_is_refused_alike_by_tag_bump_and_check:
    inheriting_cases => a_crate_inheriting_a_version_above_its_config_is_refused_alike_by_tag_bump_and_check
    { single, lockstep });

/// A member whose `package.workspace` names the root, or that an inner
/// `[workspace]` excludes, belongs to the workspace cargo resolves: the
/// release at `v3.0.0` reads the root's `3.0.0`, `tag` plans `v3.1.0`, and
/// both agree with `cargo metadata`.
fn the_cargo_workspace_is_the_one_cargo_metadata_resolves(explicit: bool) {
    assert!(tool_on_path("git"), "this test runs git");
    assert!(tool_on_path("cargo"), "this test runs cargo");
    let repo = TempDir::new().unwrap();
    let dir = repo.path();
    write(
        &dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"mid/c\"]\nresolver = \"2\"\n\n[workspace.package]\nversion = \"3.0.0\"\nedition = \"2021\"\n",
    );
    write(
        &dir.join("mid/Cargo.toml"),
        "[workspace]\nmembers = []\nexclude = [\"c\"]\n\n[workspace.package]\nversion = \"9.9.9\"\n",
    );
    let pointer = if explicit {
        "workspace = \"../..\"\n"
    } else {
        ""
    };
    write(
        &dir.join("mid/c/Cargo.toml"),
        &format!(
            "[package]\nname = \"c\"\nversion.workspace = true\nedition.workspace = true\n{pointer}"
        ),
    );
    write(&dir.join("mid/c/src/main.rs"), "fn main() {}\n");
    write(
        &dir.join(".anodizer.yaml"),
        "project_name: c\ncrates:\n  - name: c\n    path: mid/c\n    tag_template: \"v{{ .Version }}\"\n",
    );
    write(&dir.join(".gitignore"), "target/\ndist/\n");
    git(dir, &["init", "-q", "-b", "master"]);
    commit(dir, "feat: c");
    git(dir, &["tag", "v3.0.0"]);

    let metadata = Command::new("cargo")
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(dir.join("mid/c"))
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    let metadata = String::from_utf8_lossy(&metadata.stdout);
    assert!(metadata.contains("\"version\":\"3.0.0\""), "{metadata}");

    let shape = format!("package.workspace={explicit}");
    let (ok, out) = anodizer(
        dir,
        &[
            "release",
            "--dry-run",
            "--skip=build,archive,checksum,sign,sbom,publish,announce,verify-release",
        ],
    );
    assert!(ok, "{shape}: {out}");
    assert!(!out.contains("9.9.9"), "{shape}: {out}");

    write(&dir.join("mid/c/NOTE"), "x\n");
    commit(dir, "feat: more");
    let (ok, out) = anodizer(dir, &["tag", "--dry-run"]);
    assert!(ok, "{shape}: {out}");
    assert!(out.contains("new_tag=v3.1.0"), "{shape}: {out}");
}

/// A member whose `package.workspace` names the root, and one an inner
/// `[workspace]` excludes with no pointer.
fn member_cases() -> Vec<(String, bool)> {
    vec![
        ("package_workspace".to_string(), true),
        ("inner_exclude".to_string(), false),
    ]
}

case_tests!(the_cargo_workspace_is_the_one_cargo_metadata_resolves:
    member_cases => the_cargo_workspace_is_the_one_cargo_metadata_resolves
    { package_workspace, inner_exclude });

/// Where the Cargo workspace of the configured crates comes from.
#[derive(Clone, Copy, Debug)]
enum Layout {
    /// `mid/Cargo.toml` declares a `[workspace]` that excludes the crates
    /// below it, so they belong to the root's.
    NestedExclude,
    /// No `[workspace]` in the repository; the directory above it holds one
    /// whose `members` do not list the crates. cargo refuses that layout, so
    /// every command stops with cargo's message before it writes anything.
    UnlistedAncestor,
    /// Each crate names the root through `package.workspace`, past a
    /// `[workspace]` in `pkgs/` that does not list it.
    PointerAbove,
    /// The crates sit below a member (`group`) whose `package.workspace`
    /// names the root.
    AncestorMemberPointer,
    /// No `[workspace]` anywhere.
    NoWorkspace,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Single,
    Lockstep,
    PerCrate,
}

impl Layout {
    fn has_workspace(self) -> bool {
        !matches!(self, Layout::UnlistedAncestor | Layout::NoWorkspace)
    }

    /// The directory of crate `name`, relative to the repository.
    fn crate_dir(self, mode: Mode, name: &str) -> String {
        match self {
            Layout::NestedExclude => format!("mid/{name}"),
            Layout::PointerAbove => format!("pkgs/{name}"),
            Layout::AncestorMemberPointer => format!("group/{name}"),
            Layout::UnlistedAncestor | Layout::NoWorkspace if mode == Mode::Single => ".".into(),
            Layout::UnlistedAncestor | Layout::NoWorkspace => name.into(),
        }
    }
}

const OUTER_MANIFEST: &str = "[workspace]\nmembers = [\"other\"]\n";
const OUTER_LOCK: &str = "# the lockfile of an unrelated workspace\nversion = 4\n";

fn hand_lock(name: &str) -> String {
    format!("version = 4\n\n[[package]]\nname = \"{name}\"\nversion = \"1.0.0\"\n")
}

/// A repository at `outer/repo` in `layout` and `mode`, tagged at 1.0.0 with
/// one `feat` on crate `a` after the tag. Returns the repository.
fn cargo_layout(outer: &Path, layout: Layout, mode: Mode) -> std::path::PathBuf {
    let dir = outer.join("repo");
    let names: &[&str] = if mode == Mode::Single {
        &["a"]
    } else {
        &["a", "b"]
    };
    if matches!(layout, Layout::UnlistedAncestor) {
        write(&outer.join("Cargo.toml"), OUTER_MANIFEST);
        write(&outer.join("Cargo.lock"), OUTER_LOCK);
        write(
            &outer.join("other/Cargo.toml"),
            &package("other", "version = \"0.1.0\""),
        );
        write(&outer.join("other/src/lib.rs"), "");
    }
    let shared = if mode == Mode::Lockstep {
        "\n[workspace.package]\nversion = \"1.0.0\"\n"
    } else {
        ""
    };
    let decoy = "\n[workspace.package]\nversion = \"9.9.9\"\n";
    let mut members: Vec<String> = names.iter().map(|n| layout.crate_dir(mode, n)).collect();
    match layout {
        Layout::NestedExclude => write(
            &dir.join("mid/Cargo.toml"),
            &format!("[workspace]\nmembers = []\nexclude = [\"a\", \"b\"]\n{decoy}"),
        ),
        Layout::PointerAbove => write(
            &dir.join("pkgs/Cargo.toml"),
            &format!("[workspace]\nmembers = []\n{decoy}"),
        ),
        Layout::AncestorMemberPointer => {
            write(
                &dir.join("group/Cargo.toml"),
                "[package]\nname = \"group\"\nversion = \"0.1.0\"\nedition = \"2021\"\nworkspace = \"..\"\n",
            );
            write(&dir.join("group/src/lib.rs"), "");
            members.insert(0, "group".into());
        }
        Layout::UnlistedAncestor | Layout::NoWorkspace => {}
    }
    if layout.has_workspace() {
        let list: Vec<String> = members.iter().map(|m| format!("\"{m}\"")).collect();
        write(
            &dir.join("Cargo.toml"),
            &format!(
                "[workspace]\nmembers = [{}]\nresolver = \"2\"\n{shared}",
                list.join(", ")
            ),
        );
    }
    let version = if mode == Mode::Lockstep {
        "version.workspace = true"
    } else {
        "version = \"1.0.0\""
    };
    let pointer = if matches!(layout, Layout::PointerAbove) {
        "workspace = \"../..\"\n"
    } else {
        ""
    };
    let mut config = "crates:\n".to_string();
    for name in names {
        let rel = layout.crate_dir(mode, name);
        let crate_dir = dir.join(&rel);
        write(
            &crate_dir.join("Cargo.toml"),
            &format!("{}{pointer}", package(name, version)),
        );
        write(&crate_dir.join("src/main.rs"), "fn main() {}\n");
        if !layout.has_workspace() {
            write(&crate_dir.join("Cargo.lock"), &hand_lock(name));
        }
        config.push_str(&format!("  - name: {name}\n    path: {rel}\n"));
        match mode {
            Mode::Single => config.push_str(
                "    tag_template: \"v{{ .Version }}\"\n    version_sync:\n      enabled: true\n",
            ),
            Mode::PerCrate => config.push_str(&format!(
                "    tag_template: \"{name}-v{{{{ .Version }}}}\"\n"
            )),
            Mode::Lockstep => {}
        }
    }
    write(&dir.join(".anodizer.yaml"), &config);
    write(&dir.join(".gitignore"), "target/\ndist/\n");
    if layout.has_workspace() {
        let out = Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(&dir)
            .env_remove("CARGO_TARGET_DIR")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{layout:?} {mode:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    git(&dir, &["init", "-q", "-b", "master"]);
    commit(&dir, "feat: init");
    if mode == Mode::PerCrate {
        for name in names {
            git(&dir, &["tag", &format!("{name}-v1.0.0")]);
        }
    } else {
        git(&dir, &["tag", "v1.0.0"]);
    }
    write(&dir.join(layout.crate_dir(mode, "a")).join("NOTE"), "a\n");
    commit(&dir, "feat: a change");
    dir
}

/// Every Cargo workspace shape, through `tag`, `bump`, `check config`, a
/// release dry run, the determinism harness and a real `tag`, in a single
/// crate, a lockstep pair and per-crate tags. Each reads the workspace cargo
/// resolves; under a workspace above the repository that does not list its
/// crates, each stops with cargo's refusal and writes nothing. Lockstep needs a
/// `[workspace.package].version`, so the layouts without a workspace run the
/// single-crate and per-crate modes.
fn every_command_reads_the_cargo_workspace_cargo_resolves_in_every_layout_and_mode(
    (layout, mode): (Layout, Mode),
) {
    assert!(tool_on_path("git"), "this test runs git");
    assert!(tool_on_path("cargo"), "this test runs cargo");
    let outer = TempDir::new().unwrap();
    let dir = cargo_layout(outer.path(), layout, mode);
    let shape = format!("{layout:?} {mode:?}");
    let expected = if mode == Mode::PerCrate {
        "a-v1.1.0"
    } else {
        "v1.1.0"
    };
    let a_rel = layout.crate_dir(mode, "a");

    // A single crate writes its manifest only when the tag names it.
    let tag_args: &[&str] = if mode == Mode::Single {
        &["tag", "--crate", "a"]
    } else {
        &["tag"]
    };
    if matches!(layout, Layout::UnlistedAncestor) {
        unlisted_ancestor_stops_every_command(outer.path(), &dir, mode, tag_args, &shape);
        return;
    }
    let mut dry = tag_args.to_vec();
    dry.push("--dry-run");
    let (ok, out) = anodizer(&dir, &dry);
    assert!(ok, "{shape}: {out}");
    assert!(out.contains(expected), "{shape}: {out}");
    assert!(!out.contains("9.9.9"), "{shape}: {out}");

    let (ok, out) = anodizer(&dir, &["bump", "--dry-run", "--workspace"]);
    if layout.has_workspace() || mode == Mode::Single {
        assert!(ok, "{shape}: {out}");
        let row = out
            .lines()
            .find(|l| l.trim_start().starts_with("a "))
            .unwrap_or("");
        assert!(
            row.contains("1.0.0") && row.contains("1.1.0"),
            "{shape}: {out}"
        );
    } else {
        assert!(!ok, "{shape}: {out}");
        assert!(out.contains("no Cargo workspace at"), "{shape}: {out}");
    }
    assert!(!out.contains("9.9.9"), "{shape}: {out}");

    let (ok, out) = anodizer(&dir, &["check", "config"]);
    assert!(ok && !out.contains("Warning"), "{shape}: {out}");

    let mut release = vec![
        "release",
        "--dry-run",
        "--skip=build,archive,checksum,sign,sbom,publish,announce,verify-release",
    ];
    if mode == Mode::PerCrate {
        release.extend(["--crate", "a"]);
    }
    let (ok, out) = anodizer(&dir, &release);
    assert!(ok, "{shape}: {out}");
    assert!(!out.contains("9.9.9"), "{shape}: {out}");

    let (ok, out) = anodizer(&dir, tag_args);
    assert!(ok, "{shape}: {out}");
    assert!(
        git_out(&dir, &["tag", "--list"])
            .lines()
            .any(|t| t == expected),
        "{shape}: {out}"
    );
    assert_eq!(
        git_out(&dir, &["status", "--porcelain"]),
        "",
        "{shape}: {out}"
    );
    let manifest = if mode == Mode::Lockstep {
        dir.join("Cargo.toml")
    } else {
        dir.join(&a_rel).join("Cargo.toml")
    };
    assert!(
        std::fs::read_to_string(&manifest)
            .unwrap()
            .contains("version = \"1.1.0\""),
        "{shape}: {}",
        manifest.display()
    );
    // The lockfile cargo reads for crate a: the workspace's, or its own
    // when it belongs to no workspace.
    let lock_rel = if layout.has_workspace() || a_rel == "." {
        "Cargo.lock".to_string()
    } else {
        format!("{a_rel}/Cargo.lock")
    };
    let changed = git_out(&dir, &["show", "--name-only", "--format=", "HEAD"]);
    let lock = std::fs::read_to_string(dir.join(&lock_rel)).unwrap();
    assert!(changed.lines().any(|l| l == lock_rel), "{shape}: {changed}");
    assert!(
        lock.contains("name = \"a\"\nversion = \"1.1.0\""),
        "{shape}: {lock}"
    );
    let subject = git_out(&dir, &["log", "-1", "--format=%s"]);
    assert!(
        !subject.contains(" . ") && !subject.contains(" ./"),
        "{shape}: {subject}"
    );
    for decoy in ["mid/Cargo.toml", "pkgs/Cargo.toml"] {
        if let Ok(text) = std::fs::read_to_string(dir.join(decoy)) {
            assert!(text.contains("9.9.9"), "{shape}: {decoy} {text}");
        }
    }
    let report = outer.path().join("det.json");
    let report_arg = report.to_str().unwrap();
    let host = host_triple();
    let det = [
        "check",
        "determinism",
        "--runs",
        "2",
        "--stages",
        "build",
        "--targets",
        &host,
        "--report",
        report_arg,
    ];
    let (ok, out) = anodizer(&dir, &det);
    assert!(ok, "{shape}: {out}");
    assert!(!out.contains("9.9.9"), "{shape}: {out}");
}

/// Every layout in each mode, but lockstep only where a
/// `[workspace.package].version` exists.
fn layout_cases() -> Vec<(String, (Layout, Mode))> {
    [
        Layout::NestedExclude,
        Layout::UnlistedAncestor,
        Layout::PointerAbove,
        Layout::AncestorMemberPointer,
        Layout::NoWorkspace,
    ]
    .iter()
    .flat_map(|&layout| {
        [Mode::Single, Mode::Lockstep, Mode::PerCrate]
            .into_iter()
            .filter(move |&mode| mode != Mode::Lockstep || layout.has_workspace())
            .map(move |mode| (case_label(&[&layout, &mode]), (layout, mode)))
    })
    .collect()
}

case_tests!(every_command_reads_the_cargo_workspace_cargo_resolves_in_every_layout_and_mode:
    layout_cases => every_command_reads_the_cargo_workspace_cargo_resolves_in_every_layout_and_mode
    { nested_exclude_single, nested_exclude_lockstep, nested_exclude_per_crate,
      unlisted_ancestor_single, unlisted_ancestor_per_crate,
      pointer_above_single, pointer_above_lockstep, pointer_above_per_crate,
      ancestor_member_pointer_single, ancestor_member_pointer_lockstep, ancestor_member_pointer_per_crate,
      no_workspace_single, no_workspace_per_crate });

/// In a layout cargo refuses, `tag` (dry and real), `bump`, `check config`,
/// a release dry run and the determinism harness each stop with cargo's
/// message, and nothing is written: no tag, no commit, no edit in the
/// repository, and the workspace above it untouched.
fn unlisted_ancestor_stops_every_command(
    outer: &Path,
    dir: &Path,
    mode: Mode,
    tag_args: &[&str],
    shape: &str,
) {
    const REFUSAL: &str = "current package believes it's in a workspace when it's not";
    let head = git_out(dir, &["rev-parse", "HEAD"]);
    let tags = git_out(dir, &["tag", "--list"]);
    let mut dry = tag_args.to_vec();
    dry.push("--dry-run");
    let mut release = vec![
        "release",
        "--dry-run",
        "--skip=build,archive,checksum,sign,sbom,publish,announce,verify-release",
    ];
    if mode == Mode::PerCrate {
        release.extend(["--crate", "a"]);
    }
    let report = outer.join("det.json");
    let host = host_triple();
    let det = vec![
        "check",
        "determinism",
        "--runs",
        "2",
        "--stages",
        "build",
        "--targets",
        &host,
        "--report",
        report.to_str().unwrap(),
    ];
    let commands: [&[&str]; 6] = [
        &dry,
        &["bump", "--dry-run", "--workspace"],
        &["check", "config"],
        &release,
        tag_args,
        &det,
    ];
    for args in commands {
        let (ok, out) = anodizer(dir, args);
        assert!(!ok, "{shape} {args:?}: {out}");
        assert!(out.contains(REFUSAL), "{shape} {args:?}: {out}");
        assert!(!out.contains("9.9.9"), "{shape} {args:?}: {out}");
    }
    assert_eq!(git_out(dir, &["rev-parse", "HEAD"]), head, "{shape}");
    assert_eq!(git_out(dir, &["tag", "--list"]), tags, "{shape}");
    assert_eq!(git_out(dir, &["status", "--porcelain"]), "", "{shape}");
    assert_eq!(
        std::fs::read_to_string(outer.join("Cargo.toml")).unwrap(),
        OUTER_MANIFEST,
        "{shape}"
    );
    assert_eq!(
        std::fs::read_to_string(outer.join("Cargo.lock")).unwrap(),
        OUTER_LOCK,
        "{shape}"
    );
}

/// `check config` reads a crate's workspace members from the workspace cargo
/// resolves for it, past a nested `[workspace]` that excludes it, so a member
/// the published crate depends on and `crates:` leaves out is named.
#[test]
fn check_config_names_a_member_left_out_of_crates_below_a_nested_exclude() {
    assert!(tool_on_path("git"), "this test runs git");
    let repo = TempDir::new().unwrap();
    let dir = repo.path();
    write(
        &dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"mid/a\", \"mid/b\"]\nresolver = \"2\"\n",
    );
    write(
        &dir.join("mid/Cargo.toml"),
        "[workspace]\nmembers = []\nexclude = [\"a\", \"b\"]\n",
    );
    write(
        &dir.join("mid/a/Cargo.toml"),
        &package("a", "version = \"1.0.0\""),
    );
    write(&dir.join("mid/a/src/lib.rs"), "");
    write(
        &dir.join("mid/b/Cargo.toml"),
        &format!(
            "{}\n[dependencies]\na = {{ path = \"../a\", version = \"1.0.0\" }}\n",
            package("b", "version = \"1.0.0\"")
        ),
    );
    write(&dir.join("mid/b/src/main.rs"), "fn main() {}\n");
    write(
        &dir.join(".anodizer.yaml"),
        "project_name: b\ncrates:\n  - name: b\n    path: mid/b\n    tag_template: \"v{{ .Version }}\"\n    publish:\n      cargo: {}\n",
    );
    git(dir, &["init", "-q", "-b", "master"]);
    commit(dir, "feat: init");

    let (ok, out) = anodizer(dir, &["check", "config"]);
    assert!(!ok, "{out}");
    assert!(
        out.contains(
            "crate 'a' is a workspace member and an intra-workspace dependency of published \
             crate 'b', but is absent from `crates:` (cargo will fail publishing 'b')"
        ),
        "{out}"
    );
}
