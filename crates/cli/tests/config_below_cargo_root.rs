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
    let out = Command::new(env!("CARGO_BIN_EXE_anodizer"))
        .args(args)
        .current_dir(cwd)
        .env("NO_COLOR", "1")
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
#[test]
fn a_crate_inheriting_a_version_above_its_config_is_refused_alike_by_tag_bump_and_check() {
    assert!(tool_on_path("git"), "this test runs git");
    let page = anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/monorepo.md");
    for lockstep in [false, true] {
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

        let reason = "crates/x/Cargo.toml takes its version from [workspace.package].version \
                      (1.0.0) in Cargo.toml through `version.workspace = true`, so a bump of \
                      this crate alone cannot change the version cargo builds; write the \
                      crate's own `version = \"1.0.0\"` in crates/x/Cargo.toml";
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
        assert_eq!(ours, [&warning["Warning ".len()..]]);
        assert_eq!(git_out(dir, &["tag", "--list"]), "v1.0.0");
    }
}

/// A member whose `package.workspace` names the root, or that an inner
/// `[workspace]` excludes, belongs to the workspace cargo resolves: the
/// release at `v3.0.0` reads the root's `3.0.0`, `tag` plans `v3.1.0`, and
/// both agree with `cargo metadata`.
#[test]
fn the_cargo_workspace_is_the_one_cargo_metadata_resolves() {
    assert!(tool_on_path("git"), "this test runs git");
    assert!(tool_on_path("cargo"), "this test runs cargo");
    for explicit in [true, false] {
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
}
