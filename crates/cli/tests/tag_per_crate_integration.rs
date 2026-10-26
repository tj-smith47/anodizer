//! Integration tests for `anodizer tag` per-crate / hybrid-workspace mode.
//!
//! Exercises the `RepoShape::PerCrate` dispatch path: a multi-crate
//! anodizer config (flat `crates:` with >1 entry, or `workspaces:` with
//! multiple groups) with no `[workspace.package].version` → change
//! detection picks which crates to bump, one commit covers all bumps,
//! one tag per crate, push is atomic. Output: two `anodizer-output`
//! lines (`crates=[...]`, `versions={...}`).
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

mod common;
use common::run_git;

fn anodizer() -> anodizer_core::test_helpers::network_guard::Offline {
    anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
}

fn git_init(dir: &Path) {
    run_git(dir, &["init", "-q", "-b", "master"]);
    run_git(dir, &["config", "user.email", "test@test.com"]);
    run_git(dir, &["config", "user.name", "Test"]);
}

fn git_add_commit(dir: &Path, message: &str) {
    run_git(dir, &["add", "-A"]);
    run_git(dir, &["commit", "-q", "-m", message]);
}

fn git_tag_exists(dir: &Path, tag: &str) -> bool {
    let out = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(dir).args(["tag", "-l", tag]);
            cmd
        },
        "git",
    );
    !String::from_utf8_lossy(&out.stdout).trim().is_empty()
}

fn git_head_sha(dir: &Path) -> String {
    let out = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(dir).args(["rev-parse", "HEAD"]);
            cmd
        },
        "git",
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Two flat crates with per-crate `tag_template` — `crates:` style.
/// No `[workspace.package].version`; each crate carries its own version.
fn flat_two_crate_workspace(tmp: &Path) {
    fs::write(
        tmp.join("Cargo.toml"),
        r#"[workspace]
members = ["crates/core", "crates/cli"]
resolver = "2"
"#,
    )
    .unwrap();
    fs::create_dir_all(tmp.join("crates/core/src")).unwrap();
    fs::create_dir_all(tmp.join("crates/cli/src")).unwrap();
    fs::write(
        tmp.join("crates/core/Cargo.toml"),
        r#"[package]
name = "core"
version = "0.1.0"
edition = "2024"
"#,
    )
    .unwrap();
    fs::write(tmp.join("crates/core/src/lib.rs"), "").unwrap();
    fs::write(
        tmp.join("crates/cli/Cargo.toml"),
        r#"[package]
name = "cli"
version = "0.1.0"
edition = "2024"
"#,
    )
    .unwrap();
    fs::write(tmp.join("crates/cli/src/lib.rs"), "").unwrap();
    fs::write(
        tmp.join(".anodizer.yaml"),
        r#"project_name: myproj
crates:
  - name: core
    path: crates/core
    tag_template: "core-v{{ .Version }}"
    version_sync:
      enabled: true
  - name: cli
    path: crates/cli
    tag_template: "cli-v{{ .Version }}"
    version_sync:
      enabled: true
"#,
    )
    .unwrap();
}

/// Hybrid `workspaces:` config with two groups: a singleton (`group-a` →
/// `core`) and a lockstep pair (`group-b` → `bin-a` + `bin-b`).
fn hybrid_workspaces(tmp: &Path) {
    fs::write(
        tmp.join("Cargo.toml"),
        r#"[workspace]
members = ["crates/core", "crates/bin-a", "crates/bin-b"]
resolver = "2"
"#,
    )
    .unwrap();
    for (name, path) in [
        ("core", "crates/core"),
        ("bin-a", "crates/bin-a"),
        ("bin-b", "crates/bin-b"),
    ] {
        fs::create_dir_all(tmp.join(path).join("src")).unwrap();
        fs::write(
            tmp.join(path).join("Cargo.toml"),
            format!(
                "[package]\nname = \"{}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
                name
            ),
        )
        .unwrap();
        fs::write(tmp.join(path).join("src/lib.rs"), "").unwrap();
    }
    fs::write(
        tmp.join(".anodizer.yaml"),
        r#"project_name: hybrid
workspaces:
  - name: group-a
    crates:
      - name: core
        path: crates/core
        tag_template: "core-v{{ .Version }}"
        version_sync:
          enabled: true
  - name: group-b
    crates:
      - name: bin-a
        path: crates/bin-a
        tag_template: "bin-a-v{{ .Version }}"
        version_sync:
          enabled: true
      - name: bin-b
        path: crates/bin-b
        tag_template: "bin-b-v{{ .Version }}"
        version_sync:
          enabled: true
"#,
    )
    .unwrap();
}

fn read_crate_version(root: &Path, crate_path: &str) -> String {
    let text = fs::read_to_string(root.join(crate_path).join("Cargo.toml")).unwrap();
    let doc = text.parse::<toml_edit::DocumentMut>().unwrap();
    doc.get("package")
        .and_then(|p| p.get("version"))
        .and_then(|v| v.as_str())
        .unwrap()
        .to_string()
}

#[test]
fn per_crate_single_crate_change_tags_one_crate_only() {
    // Flat two-crate config: a commit touching only crates/core should
    // produce one tag (core-v0.1.1) and emit `crates=["core"]`.
    let tmp = TempDir::new().unwrap();
    flat_two_crate_workspace(tmp.path());
    git_init(tmp.path());
    git_add_commit(tmp.path(), "initial");
    // Baseline tags for both crates so change detection has a tag to diff against.
    run_git(tmp.path(), &["tag", "core-v0.1.0"]);
    run_git(tmp.path(), &["tag", "cli-v0.1.0"]);

    // Touch only crates/core.
    fs::write(tmp.path().join("crates/core/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(tmp.path(), "fix: core bug");

    let out = anodizer()
        .current_dir(tmp.path())
        .args(["tag"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "tag failed: stdout={stdout} stderr={stderr}"
    );

    assert!(
        stdout.contains("anodizer-output crates=[\"core\"]"),
        "expected crates=[\"core\"] in stdout: {stdout}"
    );
    assert!(
        stdout.contains("anodizer-output versions={\"core\":\"0.1.1\"}"),
        "expected versions={{\"core\":\"0.1.1\"}} in stdout: {stdout}"
    );
    assert!(
        git_tag_exists(tmp.path(), "core-v0.1.1"),
        "core-v0.1.1 should be created"
    );
    assert!(
        !git_tag_exists(tmp.path(), "cli-v0.1.1"),
        "cli should NOT be tagged (no changes)"
    );
    // Cargo.toml of the bumped crate.
    assert_eq!(read_crate_version(tmp.path(), "crates/core"), "0.1.1");
    // Unbumped crate stays.
    assert_eq!(read_crate_version(tmp.path(), "crates/cli"), "0.1.0");
}

#[test]
fn per_crate_multi_crate_change_tags_all_changed() {
    // Both crates touched → both tagged, both in `crates=` and `versions=`.
    let tmp = TempDir::new().unwrap();
    flat_two_crate_workspace(tmp.path());
    git_init(tmp.path());
    git_add_commit(tmp.path(), "initial");
    run_git(tmp.path(), &["tag", "core-v0.1.0"]);
    run_git(tmp.path(), &["tag", "cli-v0.1.0"]);

    fs::write(
        tmp.path().join("crates/core/src/lib.rs"),
        "// core touched\n",
    )
    .unwrap();
    fs::write(tmp.path().join("crates/cli/src/lib.rs"), "// cli touched\n").unwrap();
    git_add_commit(tmp.path(), "feat: both crates updated");

    let out = anodizer()
        .current_dir(tmp.path())
        .args(["tag"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "tag failed: stdout={stdout} stderr={stderr}"
    );

    // crates= must include both (order is config order: core then cli).
    assert!(
        stdout.contains("anodizer-output crates="),
        "expected crates= line: {stdout}"
    );
    for name in &["\"core\"", "\"cli\""] {
        assert!(
            stdout.contains(name),
            "crates= should contain {name}: {stdout}"
        );
    }
    // versions= JSON must mention both crate→version arrows.
    assert!(
        stdout.contains("anodizer-output versions="),
        "expected versions= line: {stdout}"
    );
    for pair in &["\"core\":\"0.2.0\"", "\"cli\":\"0.2.0\""] {
        assert!(
            stdout.contains(pair),
            "versions= should contain {pair}: {stdout}"
        );
    }

    assert!(git_tag_exists(tmp.path(), "core-v0.2.0"));
    assert!(git_tag_exists(tmp.path(), "cli-v0.2.0"));
}

#[test]
fn per_crate_zero_change_emits_empty_and_no_commit_no_push_exit_zero() {
    // No commits since baseline tags → run_per_crate_tag's early-return:
    // `crates=[]`, `versions={}`, no new commit, exit 0.
    let tmp = TempDir::new().unwrap();
    flat_two_crate_workspace(tmp.path());
    git_init(tmp.path());
    git_add_commit(tmp.path(), "initial");
    run_git(tmp.path(), &["tag", "core-v0.1.0"]);
    run_git(tmp.path(), &["tag", "cli-v0.1.0"]);

    let head_before = git_head_sha(tmp.path());

    let out = anodizer()
        .current_dir(tmp.path())
        .args(["tag"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "zero-change tag must exit 0: stdout={stdout} stderr={stderr}"
    );
    assert!(
        stdout.contains("anodizer-output crates=[]"),
        "expected crates=[] in stdout: {stdout}"
    );
    assert!(
        stdout.contains("anodizer-output versions={}"),
        "expected versions={{}} in stdout: {stdout}"
    );

    let head_after = git_head_sha(tmp.path());
    assert_eq!(
        head_before, head_after,
        "zero-change run must NOT create a new commit"
    );
    // No new tags either.
    assert!(!git_tag_exists(tmp.path(), "core-v0.1.1"));
    assert!(!git_tag_exists(tmp.path(), "cli-v0.1.1"));
}

#[test]
fn per_crate_hybrid_workspaces_bumps_each_group_independently() {
    // Hybrid `workspaces:` layout: group-a is a singleton (core only),
    // group-b is a lockstep pair (bin-a + bin-b). Touching one crate
    // from group-b should bump BOTH bin-a and bin-b together (lockstep
    // group propagation), while core stays untouched.
    let tmp = TempDir::new().unwrap();
    hybrid_workspaces(tmp.path());
    git_init(tmp.path());
    git_add_commit(tmp.path(), "initial");
    run_git(tmp.path(), &["tag", "core-v0.1.0"]);
    run_git(tmp.path(), &["tag", "bin-a-v0.1.0"]);
    run_git(tmp.path(), &["tag", "bin-b-v0.1.0"]);

    fs::write(tmp.path().join("crates/bin-a/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(tmp.path(), "fix: bin-a regression");

    let out = anodizer()
        .current_dir(tmp.path())
        .args(["tag"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "hybrid tag failed: stdout={stdout} stderr={stderr}"
    );

    // Both bin-a AND bin-b must be tagged (lockstep group).
    assert!(git_tag_exists(tmp.path(), "bin-a-v0.1.1"));
    assert!(git_tag_exists(tmp.path(), "bin-b-v0.1.1"));
    // core stays untouched.
    assert!(!git_tag_exists(tmp.path(), "core-v0.1.1"));

    // Output lines should mention both bin-a + bin-b.
    assert!(
        stdout.contains("\"bin-a\""),
        "crates= missing bin-a: {stdout}"
    );
    assert!(
        stdout.contains("\"bin-b\""),
        "crates= missing bin-b: {stdout}"
    );
    assert!(
        !stdout.contains("\"core\""),
        "crates= should omit core: {stdout}"
    );
    assert!(
        stdout.contains("\"bin-a\":\"0.1.1\""),
        "versions= missing bin-a: {stdout}"
    );
    assert!(
        stdout.contains("\"bin-b\":\"0.1.1\""),
        "versions= missing bin-b: {stdout}"
    );
}

#[test]
fn per_crate_custom_tag_errors_in_per_crate_mode() {
    // --custom-tag at the workspace level with no --crate is incompatible
    // with per-crate dispatch — should error (not silently discard).
    let tmp = TempDir::new().unwrap();
    flat_two_crate_workspace(tmp.path());
    git_init(tmp.path());
    git_add_commit(tmp.path(), "initial");

    let out = anodizer()
        .current_dir(tmp.path())
        .args(["tag", "--custom-tag", "v9.9.9"])
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "expected error exit, got success: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--custom-tag") && stderr.contains("per-crate"),
        "expected per-crate custom-tag error in stderr: {stderr}"
    );
}

#[test]
fn per_crate_dry_run_emits_output_but_no_tags_no_commits() {
    // --dry-run on a real change must still emit the structured output
    // lines so CI can observe the would-be tag set, but NEVER touch the
    // repo (no new commits, no new tags).
    let tmp = TempDir::new().unwrap();
    flat_two_crate_workspace(tmp.path());
    git_init(tmp.path());
    git_add_commit(tmp.path(), "initial");
    run_git(tmp.path(), &["tag", "core-v0.1.0"]);
    run_git(tmp.path(), &["tag", "cli-v0.1.0"]);

    fs::write(tmp.path().join("crates/core/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(tmp.path(), "fix: core change");

    let head_before = git_head_sha(tmp.path());

    let out = anodizer()
        .current_dir(tmp.path())
        .args(["tag", "--dry-run"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success());
    assert!(
        stdout.contains("anodizer-output crates=[\"core\"]"),
        "dry-run must still emit crates=: {stdout}"
    );
    assert!(
        stdout.contains("anodizer-output versions={\"core\":\"0.1.1\"}"),
        "dry-run must still emit versions=: {stdout}"
    );
    // Per-crate dry-run must also preview the tag creation, matching the
    // single/lockstep path's `(dry-run) would create local tag …` line.
    assert!(
        stderr.contains("(dry-run) would create local tag core-v0.1.1"),
        "dry-run must preview the per-crate tag creation: {stderr}"
    );

    let head_after = git_head_sha(tmp.path());
    assert_eq!(head_before, head_after, "--dry-run must not create commits");
    assert!(
        !git_tag_exists(tmp.path(), "core-v0.1.1"),
        "--dry-run must not create tags"
    );
}

fn read_dep_version(root: &Path, manifest_rel: &str, dep_name: &str) -> String {
    read_dep_version_in(root, manifest_rel, &["dependencies"], dep_name)
}

/// The declared version of `dep_name` in the dependency table `table_path`
/// names (`["dependencies"]`, `["workspace", "dependencies"]`, …).
fn read_dep_version_in(
    root: &Path,
    manifest_rel: &str,
    table_path: &[&str],
    dep_name: &str,
) -> String {
    let text = fs::read_to_string(root.join(manifest_rel)).unwrap();
    let doc = text.parse::<toml_edit::DocumentMut>().unwrap();
    let mut item = doc.as_item();
    for key in table_path {
        item = item
            .get(key)
            .unwrap_or_else(|| panic!("{manifest_rel}: [{}] not found", table_path.join(".")));
    }
    item.get(dep_name)
        .and_then(|d| d.get("version"))
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| panic!("{manifest_rel}: {dep_name}.version not found"))
        .to_string()
}

/// A workspace member that no release group declares is never bumped, so the
/// same-run propagation never touches minimums that reference it. The bump commit
/// must still raise them against that member's manifest version.
#[test]
fn per_crate_bump_heals_minimum_on_crate_outside_this_run() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    flat_two_crate_workspace(root);
    // A third member outside every configured group, already at 0.5.0.
    fs::write(
        root.join("Cargo.toml"),
        r#"[workspace]
members = ["crates/core", "crates/cli", "crates/util"]
resolver = "2"

[workspace.dependencies]
core = { path = "crates/core", version = "0.0.4" }
"#,
    )
    .unwrap();
    fs::create_dir_all(root.join("crates/util/src")).unwrap();
    fs::write(root.join("crates/util/src/lib.rs"), "").unwrap();
    fs::write(
        root.join("crates/util/Cargo.toml"),
        "[package]\nname = \"util\"\nversion = \"0.5.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        root.join("crates/cli/Cargo.toml"),
        r#"[package]
name = "cli"
version = "0.1.0"
edition = "2024"

[dependencies]
util = { path = "../util", version = "0.1.0" }
core = { path = "../core", version = "0.0.2" }
"#,
    )
    .unwrap();
    git_init(root);
    git_add_commit(root, "initial");
    run_git(root, &["tag", "core-v0.1.0"]);
    run_git(root, &["tag", "cli-v0.1.0"]);

    // Only core changes, so only core's group releases.
    fs::write(root.join("crates/core/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(root, "feat: core change");

    // The dry run names the minimum it would raise and writes nothing.
    let before = fs::read_to_string(root.join("crates/cli/Cargo.toml")).unwrap();
    let root_before = fs::read_to_string(root.join("Cargo.toml")).unwrap();
    let preview = anodizer()
        .current_dir(root)
        .args(["tag", "--dry-run"])
        .output()
        .unwrap();
    assert!(
        preview.status.success(),
        "tag --dry-run failed: {}",
        String::from_utf8_lossy(&preview.stderr)
    );
    let preview_err = String::from_utf8_lossy(&preview.stderr);
    assert!(
        preview_err.contains("(dry-run) would heal dependency minimum util 0.1.0 → 0.5.0"),
        "dry-run must preview the heal: {preview_err}"
    );
    // `sync_workspace_deps` reaches the top-level sections, so cli's stale
    // `core` minimum is that leg's — the preview must not claim it.
    assert!(
        !preview_err.contains("would heal dependency minimum core 0.0.2"),
        "a minimum the same-run propagation owns must not be previewed as a heal: {preview_err}"
    );
    // …but it never reaches `[workspace.dependencies]`, so that minimum on the
    // same bumped crate IS the sweep's, in both modes.
    assert!(
        preview_err
            .contains("(dry-run) would heal dependency minimum core 0.0.4 → 0.2.0 in Cargo.toml"),
        "dry-run must preview the root minimum heal: {preview_err}"
    );
    assert_eq!(
        fs::read_to_string(root.join("crates/cli/Cargo.toml")).unwrap(),
        before,
        "--dry-run must not edit manifests"
    );
    assert_eq!(
        fs::read_to_string(root.join("Cargo.toml")).unwrap(),
        root_before,
        "--dry-run must not edit the root manifest"
    );

    let out = anodizer().current_dir(root).args(["tag"]).output().unwrap();
    assert!(
        out.status.success(),
        "tag failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(git_tag_exists(root, "core-v0.2.0"));
    assert_eq!(read_crate_version(root, "crates/util"), "0.5.0");
    assert_eq!(
        read_dep_version(root, "crates/cli/Cargo.toml", "util"),
        "0.5.0"
    );

    let stderr = String::from_utf8_lossy(&out.stderr);
    // The same two lines the preview promised, and only those.
    assert!(
        stderr.contains("healed dependency minimum core 0.0.4 → 0.2.0 in Cargo.toml"),
        "the root minimum must heal: {stderr}"
    );
    assert!(
        !stderr.contains("heal dependency minimum core 0.0.2"),
        "a minimum the same-run propagation owns must not be reported as a heal: {stderr}"
    );
    assert_eq!(
        read_dep_version(root, "crates/cli/Cargo.toml", "core"),
        "0.2.0"
    );
    assert_eq!(
        read_dep_version_in(root, "Cargo.toml", &["workspace", "dependencies"], "core"),
        "0.2.0"
    );

    let show = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(root)
                .args(["show", "--stat", "--name-only", "--format=", "HEAD"]);
            cmd
        },
        "git",
    );
    let files = String::from_utf8_lossy(&show.stdout);
    assert!(
        files.lines().any(|l| l == "Cargo.toml"),
        "the healed root manifest must be inside the bump commit: {files}"
    );
}

/// Two independent Cargo workspaces in one repo: each is swept on its own root,
/// and a minimum naming a crate that belongs to the other workspace is left
/// alone — the sweep never crosses a Cargo-workspace boundary.
#[test]
fn per_crate_bump_heals_each_workspace_scope_without_crossing() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("Cargo.toml"),
        r#"[workspace]
members = ["crates/a1", "crates/a2"]
exclude = ["sub"]
resolver = "2"
"#,
    )
    .unwrap();
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::write(
        root.join("sub/Cargo.toml"),
        r#"[workspace]
members = ["crates/b1", "crates/b2"]
resolver = "2"
"#,
    )
    .unwrap();
    for (path, name, ver) in [
        ("crates/a1", "a1", "0.1.0"),
        ("crates/a2", "a2", "0.9.0"),
        ("sub/crates/b1", "b1", "0.1.0"),
        ("sub/crates/b2", "b2", "0.8.0"),
    ] {
        fs::create_dir_all(root.join(path).join("src")).unwrap();
        fs::write(root.join(path).join("src/lib.rs"), "").unwrap();
        fs::write(
            root.join(path).join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"{ver}\"\nedition = \"2024\"\n"),
        )
        .unwrap();
    }
    // a1 sets minimums on its own workspace's a2 (stale) and, across the boundary, b2.
    fs::write(
        root.join("crates/a1/Cargo.toml"),
        r#"[package]
name = "a1"
version = "0.1.0"
edition = "2024"

[dependencies]
a2 = { path = "../a2", version = "0.1.0" }
b2 = { path = "../../sub/crates/b2", version = "0.1.0" }
"#,
    )
    .unwrap();
    fs::write(
        root.join("sub/crates/b1/Cargo.toml"),
        r#"[package]
name = "b1"
version = "0.1.0"
edition = "2024"

[dependencies]
b2 = { path = "../b2", version = "0.1.0" }
"#,
    )
    .unwrap();
    fs::write(
        root.join(".anodizer.yaml"),
        r#"project_name: scopes
crates:
  - name: a1
    path: crates/a1
    tag_template: "a1-v{{ .Version }}"
    version_sync:
      enabled: true
  - name: b1
    path: sub/crates/b1
    tag_template: "b1-v{{ .Version }}"
    version_sync:
      enabled: true
"#,
    )
    .unwrap();
    git_init(root);
    git_add_commit(root, "initial");
    run_git(root, &["tag", "a1-v0.1.0"]);
    run_git(root, &["tag", "b1-v0.1.0"]);
    fs::write(root.join("crates/a1/src/lib.rs"), "// touched\n").unwrap();
    fs::write(root.join("sub/crates/b1/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(root, "feat: both crates change");

    let out = anodizer().current_dir(root).args(["tag"]).output().unwrap();
    assert!(
        out.status.success(),
        "tag failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    // Each scope heals its own stale minimum.
    assert_eq!(
        read_dep_version(root, "crates/a1/Cargo.toml", "a2"),
        "0.9.0"
    );
    assert_eq!(
        read_dep_version(root, "sub/crates/b1/Cargo.toml", "b2"),
        "0.8.0"
    );
    // b2 is no member of a1's workspace, so a1's minimum on it is not the sweep's
    // to raise even though the path resolves.
    assert_eq!(
        read_dep_version(root, "crates/a1/Cargo.toml", "b2"),
        "0.1.0"
    );
}

/// A workspace member that pins a sibling via `{ path = "...", version = "X" }`
/// must have THAT version pin rewritten when the sibling is lockstep-bumped
/// during a per-crate tag run. Without this, `cargo publish -p <sibling>`
/// later fails with "failed to select a version for the requirement
/// <sibling> = ^<old>" because the workspace resolves against the
/// pre-bump pin while the sibling's `[package].version` is already at
/// the new value. Regression for cfgd's v0.4.0 ship failure.
#[test]
fn per_crate_lockstep_group_rewrites_intra_workspace_dep_pins() {
    let tmp = TempDir::new().unwrap();

    // Two-member workspace, lockstep group. `app` depends on `lib` via
    // `{ path = "../lib", version = "0.1.0" }`.
    fs::write(
        tmp.path().join("Cargo.toml"),
        r#"[workspace]
members = ["crates/lib", "crates/app"]
resolver = "2"
"#,
    )
    .unwrap();
    fs::create_dir_all(tmp.path().join("crates/lib/src")).unwrap();
    fs::create_dir_all(tmp.path().join("crates/app/src")).unwrap();
    fs::write(
        tmp.path().join("crates/lib/Cargo.toml"),
        r#"[package]
name = "lib"
version = "0.1.0"
edition = "2024"
"#,
    )
    .unwrap();
    fs::write(tmp.path().join("crates/lib/src/lib.rs"), "").unwrap();
    fs::write(
        tmp.path().join("crates/app/Cargo.toml"),
        r#"[package]
name = "app"
version = "0.1.0"
edition = "2024"

[dependencies]
lib = { path = "../lib", version = "0.1.0" }
"#,
    )
    .unwrap();
    fs::write(tmp.path().join("crates/app/src/lib.rs"), "").unwrap();
    fs::write(
        tmp.path().join(".anodizer.yaml"),
        r#"project_name: myproj
workspaces:
  - name: group-all
    crates:
      - name: lib
        path: crates/lib
        tag_template: "lib-v{{ .Version }}"
        version_sync:
          enabled: true
      - name: app
        path: crates/app
        tag_template: "app-v{{ .Version }}"
        version_sync:
          enabled: true
"#,
    )
    .unwrap();
    git_init(tmp.path());
    git_add_commit(tmp.path(), "initial");
    run_git(tmp.path(), &["tag", "lib-v0.1.0"]);
    run_git(tmp.path(), &["tag", "app-v0.1.0"]);

    // Trigger a lockstep bump by touching the lib crate.
    fs::write(tmp.path().join("crates/lib/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(tmp.path(), "feat: lib feature");

    let out = anodizer()
        .current_dir(tmp.path())
        .args(["tag"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "tag failed: stdout={stdout} stderr={stderr}"
    );

    // Both members in the lockstep group were bumped to 0.2.0...
    assert_eq!(read_crate_version(tmp.path(), "crates/lib"), "0.2.0");
    assert_eq!(read_crate_version(tmp.path(), "crates/app"), "0.2.0");
    // ...and the intra-workspace pin in app's [dependencies] also moved.
    assert_eq!(
        read_dep_version(tmp.path(), "crates/app/Cargo.toml", "lib"),
        "0.2.0",
        "intra-workspace dep pin app→lib must be rewritten to the new version"
    );
}

#[test]
fn per_crate_no_output_when_push_fails() {
    // The `anodizer-output crates=…` / `versions=…` lines advertise a
    // successful tag+push to a downstream consumer. They must be emitted
    // only AFTER the atomic push succeeds — never before it. Push is opt-in
    // (`--push`), so drive the push explicitly; point `origin` at an
    // unreachable URL and run under `--strict` so the atomic push hard-fails;
    // the command must exit non-zero AND emit no `anodizer-output` line (a
    // pre-push emission would advertise tags that were never published).
    let tmp = TempDir::new().unwrap();
    flat_two_crate_workspace(tmp.path());
    git_init(tmp.path());
    git_add_commit(tmp.path(), "initial");
    run_git(tmp.path(), &["tag", "core-v0.1.0"]);
    run_git(tmp.path(), &["tag", "cli-v0.1.0"]);
    // Unreachable remote so the push leg fails rather than being skipped:
    // no-remote is a soft skip, so a hard push failure requires a
    // configured-but-unreachable remote.
    run_git(
        tmp.path(),
        &[
            "remote",
            "add",
            "origin",
            "file:///nonexistent/anodizer-test-bare-repo.git",
        ],
    );

    // Touch only crates/core so there is exactly one crate to tag.
    fs::write(tmp.path().join("crates/core/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(tmp.path(), "fix: core bug");

    let out = anodizer()
        .current_dir(tmp.path())
        .args(["--strict", "tag", "--push"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);

    assert!(
        !out.status.success(),
        "tag must fail when the atomic push to a bad remote fails: \
         stdout={stdout} stderr={stderr}"
    );
    assert!(
        !stdout.contains("anodizer-output"),
        "no anodizer-output line may be emitted when the push fails \
         (would advertise tags that were never pushed): stdout={stdout}"
    );
}

/// Per-crate change detection must scope each crate's `git diff -- <path>`
/// against the workspace root, not the cwd. Invoked from a member directory
/// with the root config, a commit touching `crates/core` must still be
/// detected as a `core` change (and `cli` left untouched) — before the
/// root-aware fix, the `crates/core` pathspec was resolved relative to the
/// `crates/cli` cwd, found nothing, and reported zero changed crates.
#[test]
fn per_crate_change_detection_from_subdir_scopes_to_workspace_root() {
    let tmp = TempDir::new().unwrap();
    flat_two_crate_workspace(tmp.path());
    git_init(tmp.path());
    git_add_commit(tmp.path(), "initial");
    run_git(tmp.path(), &["tag", "core-v0.1.0"]);
    run_git(tmp.path(), &["tag", "cli-v0.1.0"]);
    // Touch only crates/core.
    fs::write(tmp.path().join("crates/core/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(tmp.path(), "fix: core bug");

    let config = tmp.path().join(".anodizer.yaml");
    let out = anodizer()
        .current_dir(tmp.path().join("crates/cli"))
        .args([
            "tag",
            "--dry-run",
            "--config",
            config.to_str().expect("utf8 config path"),
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "tag --dry-run from subdir failed: stdout={stdout} stderr={stderr}"
    );
    assert!(
        stdout.contains("anodizer-output crates=[\"core\"]"),
        "from a subdir, the core change must still be detected \
         (pathspec scoped to the workspace root): stdout={stdout}"
    );
    assert!(
        stdout.contains("anodizer-output versions={\"core\":\"0.1.1\"}"),
        "expected versions={{\"core\":\"0.1.1\"}} from subdir: {stdout}"
    );
    // Dry-run must not create tags.
    assert!(
        !git_tag_exists(tmp.path(), "core-v0.1.1"),
        "dry-run must not create core-v0.1.1"
    );
}

/// Same flat two-crate fixture but with a `tag:` section spliced in.
fn flat_two_crate_workspace_with_tag_section(tmp: &Path, tag_section: &str) {
    flat_two_crate_workspace(tmp);
    let cfg = fs::read_to_string(tmp.join(".anodizer.yaml")).unwrap();
    fs::write(tmp.join(".anodizer.yaml"), format!("{cfg}{tag_section}")).unwrap();
}

/// Two `workspaces:` groups with NO `tag_template` and no `tag.tag_prefix`:
/// each group releases under its own `<name>-v` family, never one shared
/// `v` tag that the second group would collide with.
fn template_less_workspaces(tmp: &Path) {
    fs::write(
        tmp.join("Cargo.toml"),
        r#"[workspace]
members = ["crates/alpha", "crates/beta"]
resolver = "2"
"#,
    )
    .unwrap();
    for name in ["alpha", "beta"] {
        let path = format!("crates/{name}");
        fs::create_dir_all(tmp.join(&path).join("src")).unwrap();
        fs::write(
            tmp.join(&path).join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        )
        .unwrap();
        fs::write(tmp.join(&path).join("src/lib.rs"), "").unwrap();
    }
    fs::write(
        tmp.join(".anodizer.yaml"),
        r#"project_name: twin
workspaces:
  - name: alpha
    crates:
      - name: alpha
        path: crates/alpha
  - name: beta
    crates:
      - name: beta
        path: crates/beta
"#,
    )
    .unwrap();
}

#[test]
fn per_crate_groups_tag_in_their_own_family_without_a_template() {
    let tmp = TempDir::new().unwrap();
    template_less_workspaces(tmp.path());
    git_init(tmp.path());
    git_add_commit(tmp.path(), "initial");
    run_git(tmp.path(), &["tag", "alpha-v0.1.0"]);
    run_git(tmp.path(), &["tag", "beta-v0.1.0"]);

    fs::write(tmp.path().join("crates/alpha/src/lib.rs"), "// a\n").unwrap();
    git_add_commit(tmp.path(), "fix: alpha");
    fs::write(tmp.path().join("crates/beta/src/lib.rs"), "// b\n").unwrap();
    git_add_commit(tmp.path(), "fix: beta");

    let out = anodizer()
        .current_dir(tmp.path())
        .args(["tag"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "tag failed: {stdout}\n{stderr}");

    assert!(
        git_tag_exists(tmp.path(), "alpha-v0.1.1"),
        "alpha must be tagged in its own family: {stdout}\n{stderr}"
    );
    assert!(
        git_tag_exists(tmp.path(), "beta-v0.1.1"),
        "beta must be tagged in its own family: {stdout}\n{stderr}"
    );
    let out = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(tmp.path()).args(["tag", "-l", "v*"]);
            cmd
        },
        "git",
    );
    let bare_v = String::from_utf8_lossy(&out.stdout);
    assert!(
        bare_v.trim().is_empty(),
        "no group may create a bare `v` tag it would collide on: {bare_v}"
    );
}

#[test]
fn per_crate_release_branches_guard_skips_off_release_branch() {
    // The release_branches guard must protect the per-crate path too —
    // a feature branch run must tag NOTHING and emit empty output.
    let tmp = TempDir::new().unwrap();
    flat_two_crate_workspace_with_tag_section(
        tmp.path(),
        "tag:\n  release_branches:\n    - master\n",
    );
    git_init(tmp.path());
    git_add_commit(tmp.path(), "initial");
    run_git(tmp.path(), &["tag", "core-v0.1.0"]);
    run_git(tmp.path(), &["tag", "cli-v0.1.0"]);

    run_git(tmp.path(), &["checkout", "-q", "-b", "feature/oops"]);
    fs::write(tmp.path().join("crates/core/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(tmp.path(), "fix: core bug");

    let out = anodizer()
        .current_dir(tmp.path())
        .args(["tag"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "tag failed: {stdout}\n{stderr}");
    assert!(
        stdout.contains("anodizer-output crates=[]"),
        "expected empty crates output on a non-release branch: {stdout}"
    );
    assert!(
        !git_tag_exists(tmp.path(), "core-v0.1.1"),
        "no tag may be cut from a non-release branch"
    );
    // No bump commit either — the guard fires before any writeback.
    assert_eq!(read_crate_version(tmp.path(), "crates/core"), "0.1.0");
}

#[test]
fn per_crate_release_branches_guard_allows_release_branch() {
    // Control for the guard: on the configured release branch, tagging
    // proceeds normally.
    let tmp = TempDir::new().unwrap();
    flat_two_crate_workspace_with_tag_section(
        tmp.path(),
        "tag:\n  release_branches:\n    - master\n",
    );
    git_init(tmp.path());
    git_add_commit(tmp.path(), "initial");
    run_git(tmp.path(), &["tag", "core-v0.1.0"]);
    run_git(tmp.path(), &["tag", "cli-v0.1.0"]);
    fs::write(tmp.path().join("crates/core/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(tmp.path(), "fix: core bug");

    let out = anodizer()
        .current_dir(tmp.path())
        .args(["tag"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "tag failed: {stdout}\n{stderr}");
    assert!(
        git_tag_exists(tmp.path(), "core-v0.1.1"),
        "release-branch run must still tag: {stdout}\n{stderr}"
    );
}

#[test]
fn per_crate_git_api_tagging_hard_errors() {
    // git_api_tagging cannot be honored on the per-crate path; silently
    // ignoring it is the bug, so it must fail loudly.
    let tmp = TempDir::new().unwrap();
    flat_two_crate_workspace_with_tag_section(tmp.path(), "tag:\n  git_api_tagging: true\n");
    git_init(tmp.path());
    git_add_commit(tmp.path(), "initial");
    run_git(tmp.path(), &["tag", "core-v0.1.0"]);
    run_git(tmp.path(), &["tag", "cli-v0.1.0"]);
    fs::write(tmp.path().join("crates/core/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(tmp.path(), "fix: core bug");

    let out = anodizer()
        .current_dir(tmp.path())
        .args(["tag"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "git_api_tagging with per-crate mode must be a hard error"
    );
    assert!(
        stderr.contains("git_api_tagging") && stderr.contains("per-crate"),
        "error must name the unsupported combination: {stderr}"
    );
    assert!(
        !git_tag_exists(tmp.path(), "core-v0.1.1"),
        "no tag may be created when config is rejected"
    );
}

#[test]
fn per_crate_tag_pre_and_post_hooks_run_with_template_vars() {
    // tag_pre_hooks / tag_post_hooks were silently ignored on the
    // per-crate path. They must run with the same {{ .Tag }} vars the
    // single/lockstep closure provides.
    let tmp = TempDir::new().unwrap();
    flat_two_crate_workspace_with_tag_section(
        tmp.path(),
        "tag:\n  tag_pre_hooks:\n    - \"touch pre-{{ .Tag }}\"\n  tag_post_hooks:\n    - \"touch post-{{ .Tag }}\"\n",
    );
    git_init(tmp.path());
    git_add_commit(tmp.path(), "initial");
    run_git(tmp.path(), &["tag", "core-v0.1.0"]);
    run_git(tmp.path(), &["tag", "cli-v0.1.0"]);
    fs::write(tmp.path().join("crates/core/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(tmp.path(), "fix: core bug");

    let out = anodizer()
        .current_dir(tmp.path())
        .args(["tag"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "tag failed: {stdout}\n{stderr}");
    assert!(
        git_tag_exists(tmp.path(), "core-v0.1.1"),
        "tagging must proceed: {stderr}"
    );
    assert!(
        tmp.path().join("pre-core-v0.1.1").exists(),
        "tag_pre_hooks must run on the per-crate path with rendered vars"
    );
    assert!(
        tmp.path().join("post-core-v0.1.1").exists(),
        "tag_post_hooks must run after the push on the per-crate path"
    );
}

#[test]
fn per_crate_failing_post_hook_still_emits_output_payload() {
    // The tags are live (created + pushed) before post hooks run, so a
    // failing post hook must error the command WITHOUT suppressing the
    // `anodizer-output` payload — a missing payload reads as "nothing
    // tagged" to CI while live tags exist.
    let tmp = TempDir::new().unwrap();
    flat_two_crate_workspace_with_tag_section(
        tmp.path(),
        "tag:\n  tag_post_hooks:\n    - \"false\"\n",
    );
    git_init(tmp.path());
    git_add_commit(tmp.path(), "initial");
    run_git(tmp.path(), &["tag", "core-v0.1.0"]);
    run_git(tmp.path(), &["tag", "cli-v0.1.0"]);
    fs::write(tmp.path().join("crates/core/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(tmp.path(), "fix: core bug");

    let out = anodizer()
        .current_dir(tmp.path())
        .args(["tag"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "a failing post hook must error the command: {stdout}\n{stderr}"
    );
    assert!(
        git_tag_exists(tmp.path(), "core-v0.1.1"),
        "the tag exists — it was created before the post hook ran"
    );
    assert!(
        stdout.contains("anodizer-output crates=[\"core\"]"),
        "payload must be emitted before post hooks so CI can parse the \
         live tags: {stdout}\n{stderr}"
    );
    assert!(
        stdout.contains("anodizer-output versions={\"core\":\"0.1.1\"}"),
        "versions payload must also precede post hooks: {stdout}\n{stderr}"
    );
}

#[test]
fn per_crate_shared_tag_fires_hooks_once_per_unique_tag() {
    // Two explicit workspaces sharing one tag family resolve to the SAME
    // tag when both bump to the same version. Tag creation dedupes; hook
    // firing must too. `mkdir` is the detector: a second firing for the
    // same tag would fail with "File exists" and error the command.
    let tmp = TempDir::new().unwrap();
    fs::write(
        tmp.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/lib\", \"crates/app\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::create_dir_all(tmp.path().join("crates/lib/src")).unwrap();
    fs::create_dir_all(tmp.path().join("crates/app/src")).unwrap();
    for (name, path) in [("lib", "crates/lib"), ("app", "crates/app")] {
        fs::write(
            tmp.path().join(path).join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        )
        .unwrap();
        fs::write(tmp.path().join(path).join("src/lib.rs"), "").unwrap();
    }
    fs::write(
        tmp.path().join(".anodizer.yaml"),
        r#"project_name: myproj
tag:
  tag_pre_hooks:
    - "mkdir pre-{{ .Tag }}"
  tag_post_hooks:
    - "mkdir post-{{ .Tag }}"
workspaces:
  - name: ws-lib
    crates:
      - name: lib
        path: crates/lib
        tag_template: "v{{ .Version }}"
        version_sync:
          enabled: true
  - name: ws-app
    crates:
      - name: app
        path: crates/app
        tag_template: "v{{ .Version }}"
        version_sync:
          enabled: true
"#,
    )
    .unwrap();
    git_init(tmp.path());
    git_add_commit(tmp.path(), "initial");
    run_git(tmp.path(), &["tag", "v0.1.0"]);
    fs::write(tmp.path().join("crates/lib/src/lib.rs"), "// touched\n").unwrap();
    fs::write(tmp.path().join("crates/app/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(tmp.path(), "fix: both crates");

    let out = anodizer()
        .current_dir(tmp.path())
        .args(["tag"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "hooks must fire exactly once per unique tag (a second mkdir for \
         the shared tag would fail): {stdout}\n{stderr}"
    );
    assert!(git_tag_exists(tmp.path(), "v0.1.1"), "shared tag created");
    assert!(
        tmp.path().join("pre-v0.1.1").is_dir() && tmp.path().join("post-v0.1.1").is_dir(),
        "hooks fired for the shared tag"
    );
}

#[test]
#[cfg(unix)]
fn per_crate_first_release_group_does_not_inherit_previous_tag_env() {
    // ANODIZER_PREVIOUS_TAG is process env reused across the per-crate
    // group loop: a group with no previous tag must see it UNSET, not the
    // previous group's value (a wrong-crate tag range for its hooks).
    let tmp = TempDir::new().unwrap();
    fs::write(
        tmp.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/lib\", \"crates/app\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::create_dir_all(tmp.path().join("crates/lib/src")).unwrap();
    fs::create_dir_all(tmp.path().join("crates/app/src")).unwrap();
    for (name, path) in [("lib", "crates/lib"), ("app", "crates/app")] {
        fs::write(
            tmp.path().join(path).join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        )
        .unwrap();
        fs::write(tmp.path().join(path).join("src/lib.rs"), "").unwrap();
    }
    let script = tmp.path().join("record-env.sh");
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &script,
        "#!/bin/sh\necho \"${ANODIZER_CURRENT_TAG}|${ANODIZER_PREVIOUS_TAG-UNSET}\" >> hook-env.log\n",
    );
    fs::write(
        tmp.path().join(".anodizer.yaml"),
        r#"project_name: myproj
tag:
  tag_pre_hooks:
    - "./record-env.sh"
workspaces:
  - name: ws-lib
    crates:
      - name: lib
        path: crates/lib
        tag_template: "lib-v{{ .Version }}"
        version_sync:
          enabled: true
  - name: ws-app
    crates:
      - name: app
        path: crates/app
        tag_template: "app-v{{ .Version }}"
        version_sync:
          enabled: true
"#,
    )
    .unwrap();
    git_init(tmp.path());
    git_add_commit(tmp.path(), "initial");
    // Only lib has a previous tag; app is a first release (prev = None).
    run_git(tmp.path(), &["tag", "lib-v0.1.0"]);
    fs::write(tmp.path().join("crates/lib/src/lib.rs"), "// touched\n").unwrap();
    fs::write(tmp.path().join("crates/app/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(tmp.path(), "fix: both crates");

    let out = anodizer()
        .current_dir(tmp.path())
        .args(["tag"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "tag failed: {stdout}\n{stderr}");
    let log = fs::read_to_string(tmp.path().join("hook-env.log")).expect("hook ran");
    let lib_line = log
        .lines()
        .find(|l| l.starts_with("lib-v"))
        .expect("lib group hook line");
    assert_eq!(
        lib_line, "lib-v0.1.1|lib-v0.1.0",
        "lib group sees its own previous tag: {log}"
    );
    let app_line = log
        .lines()
        .find(|l| l.starts_with("app-v"))
        .expect("app group hook line");
    assert_eq!(
        app_line, "app-v0.1.0|UNSET",
        "a first-release group must not inherit the previous group's \
         ANODIZER_PREVIOUS_TAG: {log}"
    );
}

#[test]
fn per_crate_rerun_over_leftover_local_tag_is_idempotent() {
    // A prior run's leftover local tag at the same commit must not kill
    // the re-run with git's raw "tag already exists".
    let tmp = TempDir::new().unwrap();
    flat_two_crate_workspace(tmp.path());
    git_init(tmp.path());
    git_add_commit(tmp.path(), "initial");
    run_git(tmp.path(), &["tag", "core-v0.1.0"]);
    run_git(tmp.path(), &["tag", "cli-v0.1.0"]);
    fs::write(tmp.path().join("crates/core/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(tmp.path(), "fix: core bug");

    let first = anodizer()
        .current_dir(tmp.path())
        .args(["tag"])
        .output()
        .unwrap();
    assert!(first.status.success());
    assert!(git_tag_exists(tmp.path(), "core-v0.1.1"));

    // The bump commit and local tag from the first run already exist (a bare
    // run is fully local). Re-running must reuse the tag (it points at HEAD —
    // the bump commit is the last commit) instead of dying on "tag already
    // exists".
    let second = anodizer()
        .current_dir(tmp.path())
        .args(["tag"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&second.stdout);
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(
        second.status.success(),
        "re-run over leftover local tag must succeed: {stdout}\n{stderr}"
    );
}
