//! Integration tests for `anodizer tag` workspace mode.
//!
//! When no `--crate` is given and the root Cargo.toml has
//! `[workspace.package].version`, the tag command treats the whole Cargo
//! workspace as a single versioned unit: rewrites the workspace package
//! version, every member's own version (for non-inheriting members), every
//! `[workspace.dependencies]` pin, and every sibling `[dependencies]` pin;
//! commits the edits; then creates the tag.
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

fn anodizer() -> anodizer_core::test_helpers::network_guard::Offline {
    anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
}

fn run_git(dir: &Path, args: &[&str]) {
    let out = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(dir).args(args);
            cmd
        },
        "git",
    );
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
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

/// Write a two-member inheriting workspace at version 0.1.0 plus a
/// `[workspace.dependencies]` table that pins both members.
fn inheriting_workspace_with_deps(tmp: &Path) {
    fs::write(
        tmp.join("Cargo.toml"),
        r#"[workspace]
members = ["crates/a", "crates/b"]
resolver = "2"

[workspace.package]
version = "0.1.0"

[workspace.dependencies]
a = { path = "crates/a", version = "0.1.0" }
b = { path = "crates/b", version = "0.1.0" }
"#,
    )
    .unwrap();
    fs::create_dir_all(tmp.join("crates/a/src")).unwrap();
    fs::create_dir_all(tmp.join("crates/b/src")).unwrap();
    fs::write(
        tmp.join("crates/a/Cargo.toml"),
        r#"[package]
name = "a"
version.workspace = true
edition = "2024"
"#,
    )
    .unwrap();
    fs::write(tmp.join("crates/a/src/lib.rs"), "").unwrap();
    fs::write(
        tmp.join("crates/b/Cargo.toml"),
        r#"[package]
name = "b"
version.workspace = true
edition = "2024"

[dependencies]
a = { workspace = true }
"#,
    )
    .unwrap();
    fs::write(tmp.join("crates/b/src/lib.rs"), "").unwrap();
}

fn read_workspace_package_version(root: &Path) -> String {
    let text = fs::read_to_string(root.join("Cargo.toml")).unwrap();
    let doc = text.parse::<toml_edit::DocumentMut>().unwrap();
    doc.get("workspace")
        .and_then(|w| w.get("package"))
        .and_then(|p| p.get("version"))
        .and_then(|v| v.as_str())
        .unwrap()
        .to_string()
}

fn read_workspace_dep_version(root: &Path, name: &str) -> Option<String> {
    let text = fs::read_to_string(root.join("Cargo.toml")).ok()?;
    let doc = text.parse::<toml_edit::DocumentMut>().ok()?;
    let dep = doc.get("workspace")?.get("dependencies")?.get(name)?;
    if let Some(s) = dep.as_str() {
        return Some(s.to_string());
    }
    if let Some(t) = dep.as_inline_table() {
        return t.get("version").and_then(|v| v.as_str()).map(String::from);
    }
    if let Some(t) = dep.as_table() {
        return t.get("version").and_then(|v| v.as_str()).map(String::from);
    }
    None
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

#[test]
fn workspace_mode_bumps_inheriting_members_and_dep_pins() {
    let tmp = TempDir::new().unwrap();
    inheriting_workspace_with_deps(tmp.path());
    git_init(tmp.path());
    git_add_commit(tmp.path(), "initial");
    // v0.1.0 baseline tag exists, then a patch-worthy commit.
    run_git(tmp.path(), &["tag", "v0.1.0"]);
    fs::write(tmp.path().join("crates/a/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(tmp.path(), "fix: a deref issue");

    let out = anodizer()
        .current_dir(tmp.path())
        .args(["tag"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "tag failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("new_tag=v0.1.1"),
        "expected new_tag=v0.1.1 in stdout: {stdout}"
    );

    assert_eq!(read_workspace_package_version(tmp.path()), "0.1.1");
    assert_eq!(
        read_workspace_dep_version(tmp.path(), "a").as_deref(),
        Some("0.1.1")
    );
    assert_eq!(
        read_workspace_dep_version(tmp.path(), "b").as_deref(),
        Some("0.1.1")
    );
    assert!(
        git_tag_exists(tmp.path(), "v0.1.1"),
        "v0.1.1 should be created"
    );
}

#[test]
fn workspace_mode_dry_run_touches_nothing() {
    let tmp = TempDir::new().unwrap();
    inheriting_workspace_with_deps(tmp.path());
    git_init(tmp.path());
    git_add_commit(tmp.path(), "initial");
    run_git(tmp.path(), &["tag", "v0.1.0"]);
    fs::write(tmp.path().join("crates/a/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(tmp.path(), "feat: shiny new thing");

    let before_root = fs::read_to_string(tmp.path().join("Cargo.toml")).unwrap();
    let out = anodizer()
        .current_dir(tmp.path())
        .args(["tag", "--dry-run"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "tag --dry-run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let after_root = fs::read_to_string(tmp.path().join("Cargo.toml")).unwrap();
    assert_eq!(before_root, after_root, "--dry-run must not edit manifests");
    assert!(
        !git_tag_exists(tmp.path(), "v0.2.0"),
        "--dry-run must not create a tag"
    );
}

#[test]
fn workspace_mode_skipped_when_crate_flag_used() {
    // With --crate naming a crate that no configuration defines (the
    // Cargo.toml fallback config has an empty crate universe), tag must
    // hard-error with remediation rather than silently fall through to a
    // repo-wide tag the user explicitly scoped away from — and the
    // workspace must be untouched.
    let tmp = TempDir::new().unwrap();
    inheriting_workspace_with_deps(tmp.path());
    git_init(tmp.path());
    git_add_commit(tmp.path(), "initial");
    run_git(tmp.path(), &["tag", "a-v0.1.0"]);
    fs::write(tmp.path().join("crates/a/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(tmp.path(), "fix: a thing");

    let out = anodizer()
        .current_dir(tmp.path())
        .args(["tag", "--crate", "a"])
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "--crate with no configured crates must be a hard error"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("defines no crates") && stderr.contains("drop --crate"),
        "the empty-universe error must carry remediation: {stderr}"
    );
    assert_eq!(read_workspace_package_version(tmp.path()), "0.1.0");
    assert_eq!(
        read_workspace_dep_version(tmp.path(), "a").as_deref(),
        Some("0.1.0")
    );
}

#[test]
fn workspace_mode_skips_when_already_at_target() {
    // Manually-bumped Cargo.toml already at the next version: tag must still
    // create the tag but not create a redundant bump commit.
    let tmp = TempDir::new().unwrap();
    inheriting_workspace_with_deps(tmp.path());
    git_init(tmp.path());
    git_add_commit(tmp.path(), "initial");
    run_git(tmp.path(), &["tag", "v0.1.0"]);

    // Hand-bump root Cargo.toml to 0.1.1 and commit. Use `#patch` so the
    // detected bump matches the manual value; otherwise the default_bump
    // fallback would minor-bump past 0.1.1.
    let mut root = fs::read_to_string(tmp.path().join("Cargo.toml")).unwrap();
    root = root.replace("version = \"0.1.0\"", "version = \"0.1.1\"");
    fs::write(tmp.path().join("Cargo.toml"), &root).unwrap();
    git_add_commit(tmp.path(), "chore: bump workspace manually #patch");

    let head_before = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(tmp.path()).args(["rev-parse", "HEAD"]);
            cmd
        },
        "git",
    );
    let head_before = String::from_utf8_lossy(&head_before.stdout)
        .trim()
        .to_string();

    let out = anodizer()
        .current_dir(tmp.path())
        .args(["tag"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "tag failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("new_tag=v0.1.1"),
        "expected new_tag=v0.1.1: {stdout}"
    );

    let head_after = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(tmp.path()).args(["rev-parse", "HEAD"]);
            cmd
        },
        "git",
    );
    let head_after = String::from_utf8_lossy(&head_after.stdout)
        .trim()
        .to_string();

    // No redundant bump commit should be created — workspace already at target.
    assert_eq!(
        head_before, head_after,
        "workspace already at target version should not add a bump commit"
    );
    assert!(git_tag_exists(tmp.path(), "v0.1.1"));
}

// Subdirectory invocation: `tag --dry-run` must resolve the workspace root
// from the config (not the cwd), so a run from `crates/<x>` previews the same
// tag as a run from the repo root — across single, lockstep, and per-crate
// modes. A root read from the cwd's nearest `Cargo.toml` resolved a member's
// own manifest as the root from a member directory and mis-detected the repo
// shape.

struct DryRunResult {
    stdout: String,
    success: bool,
}

/// Run `tag --dry-run -q` against an explicit `--config` (the root
/// `.anodizer.yaml`) from `run_dir`. The explicit config isolates the
/// workspace-root concern: the fix climbs from the config's parent to the
/// root, so the same config resolves the same root from any subdirectory.
fn tag_dry_run_from(run_dir: &Path, config: &Path) -> DryRunResult {
    let out = anodizer()
        .current_dir(run_dir)
        .args([
            "tag",
            "--dry-run",
            "-q",
            "--config",
            config.to_str().expect("utf8 config path"),
        ])
        .output()
        .unwrap();
    DryRunResult {
        stdout: String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr),
        success: out.status.success(),
    }
}

/// Normalize the `anodizer-output versions={...}` line so two runs compare
/// equal regardless of the map's hash-iteration order: sort the comma-separated
/// entries inside the braces. (The `crates=[...]` list is order-stable.)
fn normalize_versions(out: &str) -> String {
    out.lines()
        .map(
            |line| match line.strip_prefix("anodizer-output versions={") {
                Some(rest) => {
                    let body = rest.strip_suffix('}').unwrap_or(rest);
                    let mut entries: Vec<&str> =
                        body.split(',').filter(|s| !s.is_empty()).collect();
                    entries.sort_unstable();
                    format!("anodizer-output versions={{{}}}", entries.join(","))
                }
                None => line.to_string(),
            },
        )
        .collect::<Vec<_>>()
        .join("\n")
}

fn assert_tag_subdir_matches_root(root: &Path, subdir: &str) {
    let config = root.join(".anodizer.yaml");
    let from_root = tag_dry_run_from(root, &config);
    assert!(
        from_root.success,
        "root tag --dry-run failed: {}",
        from_root.stdout
    );
    let from_subdir = tag_dry_run_from(&root.join(subdir), &config);
    assert!(
        from_subdir.success,
        "subdir tag --dry-run failed: {}",
        from_subdir.stdout
    );
    assert_eq!(
        normalize_versions(&from_subdir.stdout),
        normalize_versions(&from_root.stdout),
        "tag --dry-run from {subdir} must match the repo-root preview \
         (workspace root resolved against cwd instead of the config)"
    );
}

#[test]
fn lockstep_tag_dry_run_from_subdir_matches_root() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    inheriting_workspace_with_deps(root);
    fs::write(root.join(".anodizer.yaml"), "project_name: ws\n").unwrap();
    git_init(root);
    git_add_commit(root, "initial");
    run_git(root, &["tag", "v0.1.0"]);
    fs::write(root.join("crates/a/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(root, "fix: a deref issue");

    assert_tag_subdir_matches_root(root, "crates/a");
}

/// On a lockstep repo, `--crate <project_name>` names the shared-root
/// aggregate itself: it must behave byte-identically to a bare `tag`
/// (repo-level tagging), never fail crate-universe validation — the
/// aggregate's name is not a universe crate, but it IS the one selectable
/// spelling for the whole release unit.
#[test]
fn lockstep_tag_crate_project_name_matches_bare_tag() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    inheriting_workspace_with_deps(root);
    fs::write(root.join(".anodizer.yaml"), "project_name: ws\n").unwrap();
    git_init(root);
    git_add_commit(root, "initial");
    run_git(root, &["tag", "v0.1.0"]);
    fs::write(root.join("crates/a/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(root, "fix: a deref issue");

    let config = root.join(".anodizer.yaml");
    let bare = tag_dry_run_from(root, &config);
    assert!(bare.success, "bare tag --dry-run failed: {}", bare.stdout);

    let out = anodizer()
        .current_dir(root)
        .args([
            "tag",
            "--crate",
            "ws",
            "--dry-run",
            "-q",
            "--config",
            config.to_str().expect("utf8 config path"),
        ])
        .output()
        .unwrap();
    let by_name =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "tag --crate ws --dry-run failed: {by_name}"
    );
    assert_eq!(
        normalize_versions(&by_name),
        normalize_versions(&bare.stdout),
        "tag --crate <project_name> must match the bare tag preview on a lockstep repo"
    );

    // An unknown name still hard-errors — the carve-out is exactly the
    // aggregate's own name, not a general fall-through.
    let out = anodizer()
        .current_dir(root)
        .args([
            "tag",
            "--crate",
            "nope",
            "--dry-run",
            "--config",
            config.to_str().expect("utf8 config path"),
        ])
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "an unknown --crate name must remain a hard error"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("nope"),
        "error must name the unknown crate: {stderr}"
    );
}

#[test]
fn single_crate_tag_dry_run_from_subdir_matches_root() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/app\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("crates/app/src")).unwrap();
    fs::write(
        root.join("crates/app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(root.join("crates/app/src/lib.rs"), "").unwrap();
    fs::write(
        root.join(".anodizer.yaml"),
        "project_name: single\ncrates:\n  - name: app\n    path: crates/app\n    tag_template: \"v{{ .Version }}\"\n    version_sync:\n      enabled: true\n",
    )
    .unwrap();
    git_init(root);
    git_add_commit(root, "initial");
    run_git(root, &["tag", "v0.1.0"]);
    fs::write(root.join("crates/app/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(root, "feat: add a thing");

    assert_tag_subdir_matches_root(root, "crates/app");
}

#[test]
fn per_crate_tag_dry_run_from_subdir_matches_root() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/core\", \"crates/cli\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    for (name, ver) in [("core", "0.1.0"), ("cli", "0.2.0")] {
        fs::create_dir_all(root.join(format!("crates/{name}/src"))).unwrap();
        fs::write(
            root.join(format!("crates/{name}/Cargo.toml")),
            format!("[package]\nname = \"{name}\"\nversion = \"{ver}\"\nedition = \"2024\"\n"),
        )
        .unwrap();
        fs::write(root.join(format!("crates/{name}/src/lib.rs")), "").unwrap();
    }
    fs::write(
        root.join(".anodizer.yaml"),
        "project_name: percrate\ncrates:\n  - name: core\n    path: crates/core\n    tag_template: \"core-v{{ .Version }}\"\n  - name: cli\n    path: crates/cli\n    tag_template: \"cli-v{{ .Version }}\"\n",
    )
    .unwrap();
    git_init(root);
    git_add_commit(root, "feat: initial release");
    // No per-crate tags: both crates read as "changed" without a per-crate
    // `git log -- <path>` pathspec, so the preview's selected-crate set is
    // independent of the change-detection cwd axis (a separate concern) and
    // isolates the workspace-root resolution this guard targets.

    assert_tag_subdir_matches_root(root, "crates/cli");
}

/// Per-crate workspace mode: `bump_minor_pre_major` demotes a conventional
/// breaking change to a minor for every crate still in 0.x. Proves the
/// demotion is wired through the per-crate tagging path end-to-end, not just
/// the lockstep helper.
#[test]
fn per_crate_bump_minor_pre_major_demotes_breaking_to_minor() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/core\", \"crates/cli\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    for name in ["core", "cli"] {
        fs::create_dir_all(root.join(format!("crates/{name}/src"))).unwrap();
        fs::write(
            root.join(format!("crates/{name}/Cargo.toml")),
            format!("[package]\nname = \"{name}\"\nversion = \"0.5.0\"\nedition = \"2024\"\n"),
        )
        .unwrap();
        fs::write(root.join(format!("crates/{name}/src/lib.rs")), "").unwrap();
    }
    fs::write(
        root.join(".anodizer.yaml"),
        "project_name: percrate\ntag:\n  bump_minor_pre_major: true\ncrates:\n  - name: core\n    path: crates/core\n    tag_template: \"core-v{{ .Version }}\"\n  - name: cli\n    path: crates/cli\n    tag_template: \"cli-v{{ .Version }}\"\n",
    )
    .unwrap();
    git_init(root);
    git_add_commit(root, "chore: initial");
    run_git(root, &["tag", "core-v0.5.0"]);
    run_git(root, &["tag", "cli-v0.5.0"]);
    // A breaking change touching both crate paths.
    fs::write(root.join("crates/core/src/lib.rs"), "// break\n").unwrap();
    fs::write(root.join("crates/cli/src/lib.rs"), "// break\n").unwrap();
    git_add_commit(root, "feat!: redo the api");

    let config = root.join(".anodizer.yaml");
    let res = tag_dry_run_from(root, &config);
    assert!(
        res.success,
        "per-crate tag --dry-run failed: {}",
        res.stdout
    );
    // Pre-1.0 breaking demotes to minor: 0.5.0 -> 0.6.0, never 1.0.0.
    assert!(
        res.stdout.contains("0.6.0"),
        "expected demoted 0.6.0 in per-crate preview, got:\n{}",
        res.stdout
    );
    assert!(
        !res.stdout.contains("1.0.0"),
        "breaking change must not force 1.0.0 under bump_minor_pre_major; got:\n{}",
        res.stdout
    );
}

// `--version` explicit override

/// Read a member crate's own `[package].version`.
fn read_member_version(root: &Path, member: &str) -> String {
    let text = fs::read_to_string(root.join(member).join("Cargo.toml")).unwrap();
    let doc = text.parse::<toml_edit::DocumentMut>().unwrap();
    doc.get("package")
        .and_then(|p| p.get("version"))
        .and_then(|v| v.as_str())
        .unwrap()
        .to_string()
}

/// Lockstep workspace where `--version` (in both `1.2.3` and `v1.2.3` forms)
/// sets the workspace version verbatim, bypassing autotag derivation.
fn lockstep_version_override(arg: &str, expected_tag: &str) {
    let tmp = TempDir::new().unwrap();
    inheriting_workspace_with_deps(tmp.path());
    git_init(tmp.path());
    git_add_commit(tmp.path(), "initial");
    run_git(tmp.path(), &["tag", "v0.1.0"]);
    fs::write(tmp.path().join("crates/a/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(tmp.path(), "fix: a deref issue");

    let out = anodizer()
        .current_dir(tmp.path())
        .args(["tag", "--version", arg])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "tag --version {arg} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&format!("new_tag={expected_tag}")),
        "expected new_tag={expected_tag} in stdout: {stdout}"
    );
    // The explicit version (not the derived v0.1.1 patch) is synced into the
    // workspace manifest + dep pins before the tag.
    let bare = expected_tag.trim_start_matches('v');
    assert_eq!(read_workspace_package_version(tmp.path()), bare);
    assert_eq!(
        read_workspace_dep_version(tmp.path(), "a").as_deref(),
        Some(bare)
    );
    assert!(
        git_tag_exists(tmp.path(), expected_tag),
        "{expected_tag} should be created"
    );
    assert!(
        !git_tag_exists(tmp.path(), "v0.1.1"),
        "derived patch tag v0.1.1 must NOT be created when --version is set"
    );
}

#[test]
fn version_override_lockstep_bare_form() {
    lockstep_version_override("1.2.3", "v1.2.3");
}

#[test]
fn version_override_lockstep_v_prefixed_form() {
    lockstep_version_override("v1.2.3", "v1.2.3");
}

/// Lockstep workspace where `--version` overrides the Cargo.toml-ahead guard.
/// The workspace manifest sits at 0.4.0 (ahead of the v0.2.0 tag, so autotag's
/// guard would lift the derived patch 0.2.1 to 0.4.0), yet `--version 0.3.0`
/// wins and a warning naming the derived 0.4.0 is emitted.
#[test]
fn version_override_beats_cargo_ahead_guard_and_warns() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    // A lockstep workspace whose [workspace.package].version is manually ahead
    // of the previous tag, the exact condition the Cargo.toml-ahead guard fires
    // on.
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/a\"]\nresolver = \"2\"\n\n[workspace.package]\nversion = \"0.4.0\"\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("crates/a/src")).unwrap();
    fs::write(
        root.join("crates/a/Cargo.toml"),
        "[package]\nname = \"a\"\nversion.workspace = true\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(root.join("crates/a/src/lib.rs"), "").unwrap();
    git_init(root);
    git_add_commit(root, "initial");
    run_git(root, &["tag", "v0.2.0"]);
    fs::write(root.join("crates/a/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(root, "fix: something");

    let out = anodizer()
        .current_dir(root)
        .args(["tag", "--version", "0.3.0"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "tag --version failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let combined =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert!(
        combined.contains("new_tag=v0.3.0"),
        "explicit v0.3.0 must win over Cargo-ahead 0.4.0: {combined}"
    );
    // The warning names the explicit version and the fully-derived version
    // (0.4.0 — the value the Cargo.toml-ahead guard would have produced).
    assert!(
        combined.contains("--version 0.3.0 overrides the derived version 0.4.0"),
        "expected a warning naming explicit 0.3.0 and derived 0.4.0: {combined}"
    );
    assert_eq!(read_workspace_package_version(root), "0.3.0");
    assert!(git_tag_exists(root, "v0.3.0"));
    assert!(!git_tag_exists(root, "v0.4.0"));
}

/// An ill-formed `--version` value fails cleanly with a non-zero exit before
/// any tag is created.
#[test]
fn version_override_invalid_errors() {
    let tmp = TempDir::new().unwrap();
    inheriting_workspace_with_deps(tmp.path());
    git_init(tmp.path());
    git_add_commit(tmp.path(), "initial");

    let out = anodizer()
        .current_dir(tmp.path())
        .args(["tag", "--version", "not-a-version"])
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "invalid --version must exit non-zero"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("not a valid semver"),
        "expected a semver-validation error: {stderr}"
    );
}

// dependency-minimum healing

/// Read a member manifest's `[dependencies].<dep>.version`.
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
    let dep = item
        .get(dep_name)
        .unwrap_or_else(|| panic!("{manifest_rel}: {dep_name} not found"));
    if let Some(s) = dep.as_str() {
        return s.to_string();
    }
    dep.get("version")
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| panic!("{manifest_rel}: {dep_name}.version not found"))
        .to_string()
}

/// Lockstep workspace whose member `c` already carries the version the next tag
/// resolves to (so its plan row is `Skip`), while `b` still requires it at a
/// pre-bump `0.0.1`.
fn lockstep_workspace_with_skipped_member(tmp: &Path) {
    fs::write(
        tmp.join("Cargo.toml"),
        r#"[workspace]
members = ["crates/a", "crates/b", "crates/c"]
resolver = "2"

[workspace.package]
version = "0.1.0"

[workspace.dependencies]
a = { path = "crates/a", version = "0.0.3" }
"#,
    )
    .unwrap();
    for name in ["a", "b", "c"] {
        fs::create_dir_all(tmp.join(format!("crates/{name}/src"))).unwrap();
        fs::write(tmp.join(format!("crates/{name}/src/lib.rs")), "").unwrap();
    }
    fs::write(
        tmp.join("crates/a/Cargo.toml"),
        "[package]\nname = \"a\"\nversion.workspace = true\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        tmp.join("crates/b/Cargo.toml"),
        r#"[package]
name = "b"
version.workspace = true
edition = "2024"

[dependencies]
a = { workspace = true }
c = { path = "../c", version = "0.0.1" }
"#,
    )
    .unwrap();
    fs::write(
        tmp.join("crates/c/Cargo.toml"),
        "[package]\nname = \"c\"\nversion = \"0.2.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
}

/// A lockstep member already at the target version is skipped by the plan, so
/// the same-run propagation never looks at minimums that reference it. The bump
/// commit must still raise them.
#[test]
fn lockstep_bump_heals_stale_minimum_on_skipped_member() {
    let tmp = TempDir::new().unwrap();
    lockstep_workspace_with_skipped_member(tmp.path());
    git_init(tmp.path());
    git_add_commit(tmp.path(), "initial");
    run_git(tmp.path(), &["tag", "v0.1.0"]);
    fs::write(tmp.path().join("crates/a/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(tmp.path(), "feat: a shiny thing");

    let out = anodizer()
        .current_dir(tmp.path())
        .args(["tag"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "tag failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(read_workspace_package_version(tmp.path()), "0.2.0");
    // c was never bumped (it was already at 0.2.0), yet b's minimum on it heals.
    assert_eq!(read_member_version(tmp.path(), "crates/c"), "0.2.0");
    assert_eq!(
        read_dep_version(tmp.path(), "crates/b/Cargo.toml", "c"),
        "0.2.0"
    );

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("healed dependency minimum c 0.0.1 → 0.2.0"),
        "the heal must be reported: {stderr}"
    );
    assert!(
        !stderr.contains("healed dependency minimum a "),
        "a minimum the same-run propagation owns must not be reported as a heal: {stderr}"
    );
    // Stale against `a`'s new version, yet the dep-spec propagation reaches
    // `[workspace.dependencies]` too, so it is raised there and not by the sweep.
    assert_eq!(
        read_dep_version_in(
            tmp.path(),
            "Cargo.toml",
            &["workspace", "dependencies"],
            "a"
        ),
        "0.2.0"
    );

    let show = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(tmp.path()).args([
                "show",
                "--stat",
                "--name-only",
                "--format=",
                "HEAD",
            ]);
            cmd
        },
        "git",
    );
    let files = String::from_utf8_lossy(&show.stdout);
    assert!(
        files.contains("crates/b/Cargo.toml"),
        "the healed manifest must be inside the bump commit: {files}"
    );
}

/// The same heal, previewed: `--dry-run` names the minimum it would raise and
/// leaves the manifest byte-for-byte alone.
#[test]
fn lockstep_dry_run_previews_heal_and_writes_nothing() {
    let tmp = TempDir::new().unwrap();
    lockstep_workspace_with_skipped_member(tmp.path());
    git_init(tmp.path());
    git_add_commit(tmp.path(), "initial");
    run_git(tmp.path(), &["tag", "v0.1.0"]);
    fs::write(tmp.path().join("crates/a/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(tmp.path(), "feat: a shiny thing");

    let before = fs::read_to_string(tmp.path().join("crates/b/Cargo.toml")).unwrap();
    let root_before = fs::read_to_string(tmp.path().join("Cargo.toml")).unwrap();
    let out = anodizer()
        .current_dir(tmp.path())
        .args(["tag", "--dry-run"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "tag --dry-run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("(dry-run) would heal dependency minimum c 0.0.1 → 0.2.0"),
        "dry-run must preview the heal: {stderr}"
    );
    // `a` is bumped by this run, so its minimum belongs to the same-run
    // propagation; previewing it as a heal would announce an edit the real run
    // attributes elsewhere.
    assert!(
        !stderr.contains("would heal dependency minimum a "),
        "a minimum the same-run propagation owns must not be previewed as a heal: {stderr}"
    );
    assert_eq!(
        fs::read_to_string(tmp.path().join("Cargo.toml")).unwrap(),
        root_before,
        "--dry-run must not edit the root manifest"
    );
    assert_eq!(
        fs::read_to_string(tmp.path().join("crates/b/Cargo.toml")).unwrap(),
        before,
        "--dry-run must not edit manifests"
    );
}

/// Single-crate mode: the configured crate's own bump propagates its own
/// version, but a minimum on an unreleased sibling is outside that propagation.
/// The bump commit heals it against the sibling's manifest version.
#[test]
fn single_crate_bump_heals_minimum_on_unreleased_sibling() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/app\", \"crates/util\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    for (name, ver) in [("app", "0.1.0"), ("util", "0.5.0")] {
        fs::create_dir_all(root.join(format!("crates/{name}/src"))).unwrap();
        fs::write(root.join(format!("crates/{name}/src/lib.rs")), "").unwrap();
        fs::write(
            root.join(format!("crates/{name}/Cargo.toml")),
            format!("[package]\nname = \"{name}\"\nversion = \"{ver}\"\nedition = \"2024\"\n"),
        )
        .unwrap();
    }
    fs::write(
        root.join("crates/app/Cargo.toml"),
        r#"[package]
name = "app"
version = "0.1.0"
edition = "2024"

[dependencies]
util = { path = "../util", version = "0.1.0" }
"#,
    )
    .unwrap();
    fs::write(
        root.join(".anodizer.yaml"),
        "project_name: single\ncrates:\n  - name: app\n    path: crates/app\n    tag_template: \"v{{ .Version }}\"\n    version_sync:\n      enabled: true\n",
    )
    .unwrap();
    git_init(root);
    git_add_commit(root, "initial");
    run_git(root, &["tag", "v0.1.0"]);
    fs::write(root.join("crates/app/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(root, "feat: app change");

    // The preview names the same minimum and leaves the tree untouched — the one
    // shape where `sync_workspace_deps` previews its own edits alongside.
    let before = fs::read_to_string(root.join("crates/app/Cargo.toml")).unwrap();
    let preview = anodizer()
        .current_dir(root)
        .args(["tag", "--crate", "app", "--dry-run"])
        .output()
        .unwrap();
    assert!(
        preview.status.success(),
        "tag --dry-run failed: {}",
        String::from_utf8_lossy(&preview.stderr)
    );
    assert!(
        String::from_utf8_lossy(&preview.stderr)
            .contains("(dry-run) would heal dependency minimum util 0.1.0 → 0.5.0"),
        "dry-run must preview the heal: {}",
        String::from_utf8_lossy(&preview.stderr)
    );
    assert_eq!(
        fs::read_to_string(root.join("crates/app/Cargo.toml")).unwrap(),
        before,
        "--dry-run must not edit manifests"
    );
    let status = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(root).args(["status", "--porcelain"]);
            cmd
        },
        "git",
    );
    assert_eq!(
        String::from_utf8_lossy(&status.stdout).trim(),
        "",
        "--dry-run must leave the tree clean"
    );

    let out = anodizer()
        .current_dir(root)
        .args(["tag", "--crate", "app"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "tag failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(read_member_version(root, "crates/app"), "0.2.0");
    assert_eq!(read_member_version(root, "crates/util"), "0.5.0");
    assert_eq!(
        read_dep_version(root, "crates/app/Cargo.toml", "util"),
        "0.5.0"
    );
}

/// The stranded-bump topology: a bump commit gets its tag but never reaches
/// the branch, so the branch keeps a minimum that references a sibling at a
/// version the sibling's manifest has already moved past. The next run's bump
/// commit must heal it even though that sibling is not part of the run.
#[test]
fn stranded_bump_master_behind_latest_tag_heals() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/core\", \"crates/cli\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    for name in ["core", "cli"] {
        fs::create_dir_all(root.join(format!("crates/{name}/src"))).unwrap();
        fs::write(root.join(format!("crates/{name}/src/lib.rs")), "").unwrap();
    }
    fs::write(
        root.join("crates/core/Cargo.toml"),
        "[package]\nname = \"core\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        root.join("crates/cli/Cargo.toml"),
        r#"[package]
name = "cli"
version = "0.1.0"
edition = "2024"

[dependencies]
core = { path = "../core", version = "0.1.0" }
"#,
    )
    .unwrap();
    fs::write(
        root.join(".anodizer.yaml"),
        "project_name: stranded\ncrates:\n  - name: core\n    path: crates/core\n    tag_template: \"core-v{{ .Version }}\"\n    version_sync:\n      enabled: true\n  - name: cli\n    path: crates/cli\n    tag_template: \"cli-v{{ .Version }}\"\n    version_sync:\n      enabled: true\n",
    )
    .unwrap();
    git_init(root);
    git_add_commit(root, "initial");
    run_git(root, &["tag", "core-v0.1.0"]);
    run_git(root, &["tag", "cli-v0.1.0"]);

    // Release core: its bump commit carries core 0.2.0 AND cli's 0.2.0 minimum.
    fs::write(root.join("crates/core/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(root, "feat: core change");
    let out = anodizer().current_dir(root).args(["tag"]).output().unwrap();
    assert!(
        out.status.success(),
        "first tag failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(git_tag_exists(root, "core-v0.2.0"));
    assert_eq!(
        read_dep_version(root, "crates/cli/Cargo.toml", "core"),
        "0.2.0"
    );

    // The branch never absorbs that bump commit; the tag keeps pointing at it.
    run_git(root, &["reset", "--hard", "HEAD~1"]);
    // Only core's own version is restored onto the branch — the minimum drift the
    // stranded commit was carrying stays behind.
    fs::write(
        root.join("crates/core/Cargo.toml"),
        "[package]\nname = \"core\"\nversion = \"0.2.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    git_add_commit(root, "chore: restore the version the stranded bump carried");
    assert_eq!(
        read_dep_version(root, "crates/cli/Cargo.toml", "core"),
        "0.1.0",
        "the branch must start this run with the drifted minimum"
    );

    // Release cli only. core is not in this run, so nothing propagates its
    // version — the heal is the only thing that can fix cli's minimum.
    fs::write(root.join("crates/cli/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(root, "feat: cli change");
    let out = anodizer().current_dir(root).args(["tag"]).output().unwrap();
    assert!(
        out.status.success(),
        "second tag failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(git_tag_exists(root, "cli-v0.2.0"));
    assert_eq!(read_member_version(root, "crates/core"), "0.2.0");
    assert_eq!(
        read_dep_version(root, "crates/cli/Cargo.toml", "core"),
        "0.2.0",
        "the stranded minimum must heal against core's manifest version"
    );
}

/// Build a per-crate (independently versioned) workspace with two distinctly
/// prefixed crates and a baseline tag for each.
fn per_crate_workspace(root: &Path) {
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/core\", \"crates/cli\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    for (name, ver) in [("core", "0.1.0"), ("cli", "0.2.0")] {
        fs::create_dir_all(root.join(format!("crates/{name}/src"))).unwrap();
        fs::write(
            root.join(format!("crates/{name}/Cargo.toml")),
            format!("[package]\nname = \"{name}\"\nversion = \"{ver}\"\nedition = \"2024\"\n"),
        )
        .unwrap();
        fs::write(root.join(format!("crates/{name}/src/lib.rs")), "").unwrap();
    }
    fs::write(
        root.join(".anodizer.yaml"),
        "project_name: percrate\ncrates:\n  - name: core\n    path: crates/core\n    tag_template: \"core-v{{ .Version }}\"\n    version_sync:\n      enabled: true\n  - name: cli\n    path: crates/cli\n    tag_template: \"cli-v{{ .Version }}\"\n    version_sync:\n      enabled: true\n",
    )
    .unwrap();
    git_init(root);
    git_add_commit(root, "initial");
    run_git(root, &["tag", "core-v0.1.0"]);
    run_git(root, &["tag", "cli-v0.2.0"]);
}

/// A bare `--version` in per-crate mode is rejected — one version across
/// independently versioned crates would corrupt their cadences — with guidance
/// pointing at the `--crate` selector.
#[test]
fn version_override_rejected_in_per_crate_mode() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    per_crate_workspace(root);
    fs::write(root.join("crates/core/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(root, "feat: core change");

    let out = anodizer()
        .current_dir(root)
        .args(["tag", "--version", "5.0.0"])
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "--version without --crate must be rejected in per-crate mode"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("per-crate") && stderr.contains("--crate"),
        "rejection must point at the --crate alternative: {stderr}"
    );
    assert!(!git_tag_exists(root, "core-v5.0.0"));
    assert!(!git_tag_exists(root, "cli-v5.0.0"));
}

/// The submitter moderation-queue advisory is verbose-only: hidden at the
/// default log level, and printed exactly once per invocation under `--verbose`
/// on BOTH tag paths. The `--crate` path used to re-load the config inside the
/// crate lookup, which would double the advisory if it re-emitted per load.
#[test]
fn tag_crate_path_emits_static_config_warnings_once() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    per_crate_workspace(root);
    fs::write(
        root.join(".anodizer.yaml"),
        "project_name: percrate\ncrates:\n  - name: core\n    path: crates/core\n    tag_template: \"core-v{{ .Version }}\"\n    version_sync:\n      enabled: true\n    publish:\n      chocolatey:\n        required: true\n  - name: cli\n    path: crates/cli\n    tag_template: \"cli-v{{ .Version }}\"\n    version_sync:\n      enabled: true\n",
    )
    .unwrap();
    git_add_commit(root, "chore: require chocolatey on core");
    fs::write(root.join("crates/core/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(root, "feat: core change");

    for base in [
        vec!["tag", "--dry-run"],
        vec!["tag", "--crate", "core", "--dry-run"],
    ] {
        // Default log level: the advisory is hidden.
        let out = anodizer().current_dir(root).args(&base).output().unwrap();
        assert!(
            out.status.success(),
            "{base:?} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            stderr.matches("publisher 'chocolatey'").count(),
            0,
            "moderation-queue advisory must be hidden at the default level for {base:?}: {stderr}"
        );

        // `--verbose`: the advisory appears exactly once (no per-load doubling).
        let mut verbose_args = base.clone();
        verbose_args.push("--verbose");
        let out = anodizer()
            .current_dir(root)
            .args(&verbose_args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{verbose_args:?} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            stderr.matches("publisher 'chocolatey'").count(),
            1,
            "moderation-queue advisory must print exactly once under --verbose for {verbose_args:?}: {stderr}"
        );
    }
}

/// `--version` WITH `--crate` in per-crate mode sets exactly that one crate's
/// version, leaving its siblings untouched.
#[test]
fn version_override_with_crate_in_per_crate_mode() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    per_crate_workspace(root);
    fs::write(root.join("crates/core/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(root, "feat: core change");

    let out = anodizer()
        .current_dir(root)
        .args(["tag", "--crate", "core", "--version", "5.0.0"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "tag --crate core --version 5.0.0 failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("new_tag=core-v5.0.0"),
        "expected new_tag=core-v5.0.0: {stdout}"
    );
    assert!(git_tag_exists(root, "core-v5.0.0"));
    assert_eq!(read_member_version(root, "crates/core"), "5.0.0");
    // The sibling crate is untouched: no cli tag, manifest stays at 0.2.0.
    assert!(!git_tag_exists(root, "cli-v5.0.0"));
    assert_eq!(read_member_version(root, "crates/cli"), "0.2.0");
}

// Mixed configs: top-level `crates:` alongside `workspaces:`

/// Mixed shape, shared-prefix top-levels: `alpha` + `beta` (both
/// `v{{ Version }}`) next to a workspace crate. A feat on alpha and a fix on
/// beta must cut ONE shared v0.2.0 — never divergent v0.2.0 AND v0.1.1 tags
/// into the same `v*` namespace (which would cross-contaminate every member's
/// next change detection).
#[test]
fn mixed_shared_prefix_top_levels_cut_one_shared_tag() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/alpha\", \"crates/beta\", \"tools/gamma\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    for (name, dir) in [
        ("alpha", "crates/alpha"),
        ("beta", "crates/beta"),
        ("gamma", "tools/gamma"),
    ] {
        fs::create_dir_all(root.join(dir).join("src")).unwrap();
        fs::write(
            root.join(dir).join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        )
        .unwrap();
        fs::write(root.join(dir).join("src/lib.rs"), "").unwrap();
    }
    fs::write(
        root.join(".anodizer.yaml"),
        r#"project_name: mixed
crates:
  - name: alpha
    path: crates/alpha
    tag_template: "v{{ .Version }}"
  - name: beta
    path: crates/beta
    tag_template: "v{{ .Version }}"
workspaces:
  - name: tools
    crates:
      - name: gamma
        path: tools/gamma
        tag_template: "gamma-v{{ .Version }}"
"#,
    )
    .unwrap();
    git_init(root);
    git_add_commit(root, "chore: initial");
    run_git(root, &["tag", "v0.1.0"]);
    run_git(root, &["tag", "gamma-v0.1.0"]);

    fs::write(root.join("crates/alpha/src/lib.rs"), "// feature\n").unwrap();
    git_add_commit(root, "feat: alpha grows a feature");
    fs::write(root.join("crates/beta/src/lib.rs"), "// fix\n").unwrap();
    git_add_commit(root, "fix: beta stops crashing");

    let config = root.join(".anodizer.yaml");
    let res = tag_dry_run_from(root, &config);
    assert!(res.success, "mixed tag --dry-run failed: {}", res.stdout);
    // One aggregate group: both members reach the SAME 0.2.0 (feat wins).
    assert!(
        res.stdout.contains("\"alpha\":\"0.2.0\"") && res.stdout.contains("\"beta\":\"0.2.0\""),
        "alpha and beta must share one 0.2.0 version, got:\n{}",
        res.stdout
    );
    assert!(
        !res.stdout.contains("0.1.1"),
        "no divergent patch tag may be cut into the shared v* namespace, got:\n{}",
        res.stdout
    );
    // The untouched workspace crate stays quiet.
    assert!(
        !res.stdout.contains("\"gamma\""),
        "gamma had no changes and must not be tagged, got:\n{}",
        res.stdout
    );
}

/// A per-crate track's FIRST tag starts from the crate's own
/// `[package].version` (the Cargo-ahead guard, mirroring lockstep), not from
/// the `initial_version` 0.0.0 sentinel.
#[test]
fn per_crate_first_tag_starts_from_cargo_version() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/core\", \"crates/cli\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    for (name, ver) in [("core", "0.1.0"), ("cli", "0.3.0")] {
        fs::create_dir_all(root.join(format!("crates/{name}/src"))).unwrap();
        fs::write(
            root.join(format!("crates/{name}/Cargo.toml")),
            format!("[package]\nname = \"{name}\"\nversion = \"{ver}\"\nedition = \"2024\"\n"),
        )
        .unwrap();
        fs::write(root.join(format!("crates/{name}/src/lib.rs")), "").unwrap();
    }
    fs::write(
        root.join(".anodizer.yaml"),
        "project_name: percrate\ncrates:\n  - name: core\n    path: crates/core\n    tag_template: \"core-v{{ .Version }}\"\n  - name: cli\n    path: crates/cli\n    tag_template: \"cli-v{{ .Version }}\"\n",
    )
    .unwrap();
    git_init(root);
    git_add_commit(root, "feat: initial release");

    let config = root.join(".anodizer.yaml");
    let res = tag_dry_run_from(root, &config);
    assert!(res.success, "first-tag dry-run failed: {}", res.stdout);
    assert!(
        res.stdout.contains("\"core\":\"0.1.0\"") && res.stdout.contains("\"cli\":\"0.3.0\""),
        "each first tag must start from that crate's [package].version, got:\n{}",
        res.stdout
    );
    assert!(
        !res.stdout.contains("0.0.0"),
        "the initial_version sentinel must not leak into a first tag when the manifest \
         carries a real version, got:\n{}",
        res.stdout
    );
}

/// `tag --crate <unknown>` is a hard error naming the known crates — never a
/// silent fall-through to REPO-LEVEL tagging (default `v` prefix, no path
/// scoping), which could cut and push a wrong repo-wide tag from a typo.
#[test]
fn tag_unknown_crate_hard_errors_naming_known_crates() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/core\", \"crates/cli\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    for name in ["core", "cli"] {
        fs::create_dir_all(root.join(format!("crates/{name}/src"))).unwrap();
        fs::write(
            root.join(format!("crates/{name}/Cargo.toml")),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"),
        )
        .unwrap();
        fs::write(root.join(format!("crates/{name}/src/lib.rs")), "").unwrap();
    }
    fs::write(
        root.join(".anodizer.yaml"),
        "project_name: percrate\ncrates:\n  - name: core\n    path: crates/core\n    tag_template: \"core-v{{ .Version }}\"\n  - name: cli\n    path: crates/cli\n    tag_template: \"cli-v{{ .Version }}\"\n",
    )
    .unwrap();
    git_init(root);
    git_add_commit(root, "feat: initial release");

    let out = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = anodizer();
            cmd.current_dir(root).args(["tag", "--crate", "nope"]);
            cmd
        },
        "anodizer",
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "tag --crate nope must fail, got stdout:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        stderr.contains("nope") && stderr.contains("core") && stderr.contains("cli"),
        "error must name the unknown crate and the known ones, got:\n{stderr}"
    );
    assert!(
        !git_tag_exists(root, "v0.1.0") && !git_tag_exists(root, "v0.2.0"),
        "no repo-level tag may be created from an unknown --crate"
    );
}

/// A one-crate repo whose crate declares its own `tag_template` tags in that
/// template's family even when `tag.tag_prefix` names another one: the prefix
/// is the family only for a crate that declares no template, and every other
/// command reads the crate's own.
#[test]
fn repo_level_tag_prefers_the_crate_template_over_the_tag_prefix() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/app\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("crates/app/src")).unwrap();
    fs::write(
        root.join("crates/app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(root.join("crates/app/src/lib.rs"), "").unwrap();
    fs::write(
        root.join(".anodizer.yaml"),
        "project_name: single\ntag:\n  tag_prefix: \"rel-\"\ncrates:\n  - name: app\n    path: crates/app\n    tag_template: \"app-v{{ .Version }}\"\n",
    )
    .unwrap();
    git_init(root);
    git_add_commit(root, "initial");
    run_git(root, &["tag", "app-v0.1.0"]);
    fs::write(root.join("crates/app/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(root, "fix: a deref issue");

    let out = tag_dry_run_from(root, &root.join(".anodizer.yaml"));
    assert!(out.success, "tag --dry-run failed: {}", out.stdout);
    assert!(
        out.stdout.contains("new_tag=app-v0.1.1"),
        "expected new_tag=app-v0.1.1: {}",
        out.stdout
    );
}

/// A one-crate `crates:` repo with no explicit `tag.tag_prefix` must tag in
/// that crate's own family (`app-v0.1.1`), not in the `v` family the
/// repo-level default would otherwise create — every other command (bump,
/// changelog, `--crate app`, the release stage) resolves the crate's
/// `tag_family_template()`.
#[test]
fn repo_level_tag_uses_the_crate_tag_family() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/app\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("crates/app/src")).unwrap();
    fs::write(
        root.join("crates/app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(root.join("crates/app/src/lib.rs"), "").unwrap();
    fs::write(
        root.join(".anodizer.yaml"),
        "project_name: single\ncrates:\n  - name: app\n    path: crates/app\n",
    )
    .unwrap();
    git_init(root);
    git_add_commit(root, "initial");
    run_git(root, &["tag", "app-v0.1.0"]);
    fs::write(root.join("crates/app/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(root, "fix: a deref issue");

    let out = tag_dry_run_from(root, &root.join(".anodizer.yaml"));
    assert!(out.success, "tag --dry-run failed: {}", out.stdout);
    assert!(
        out.stdout.contains("new_tag=app-v0.1.1"),
        "expected new_tag=app-v0.1.1: {}",
        out.stdout
    );
}

/// A zero-padded tag (`v2024.02.03`) is read as `2024.2.3`, as GoReleaser
/// reads a CalVer tag: it stays the bump base and a `fix:` plans
/// `v2024.2.4`, in every config mode. A base that dropped it would fall back
/// to the first version and cut a tag below the existing ones.
#[test]
fn a_zero_padded_tag_is_the_bump_base_in_every_config_mode() {
    let write_crate = |root: &Path, dir: &str, name: &str, version: &str| {
        fs::create_dir_all(root.join(dir).join("src")).unwrap();
        let version_line = if version.is_empty() {
            "version.workspace = true".to_string()
        } else {
            format!("version = \"{version}\"")
        };
        fs::write(
            root.join(dir).join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\n{version_line}\nedition = \"2021\"\n"),
        )
        .unwrap();
        fs::write(root.join(dir).join("src/lib.rs"), "").unwrap();
    };
    // (mode, the family prefix, the path the fix changes)
    for (mode, prefix, touched) in [
        ("single-crate", "v", "src/lib.rs"),
        ("lockstep", "v", "crates/a/src/lib.rs"),
        ("per-crate", "core-v", "crates/core/src/lib.rs"),
    ] {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        match mode {
            "single-crate" => {
                write_crate(root, ".", "demo", "2024.2.3");
                fs::write(root.join(".anodizer.yaml"), "project_name: demo\n").unwrap();
            }
            "lockstep" => {
                fs::write(
                    root.join("Cargo.toml"),
                    "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\nresolver = \"2\"\n\n[workspace.package]\nversion = \"2024.2.3\"\n",
                )
                .unwrap();
                write_crate(root, "crates/a", "a", "");
                write_crate(root, "crates/b", "b", "");
                fs::write(root.join(".anodizer.yaml"), "project_name: demo\n").unwrap();
            }
            _ => {
                fs::write(
                    root.join("Cargo.toml"),
                    "[workspace]\nmembers = [\"crates/core\", \"crates/cli\"]\nresolver = \"2\"\n",
                )
                .unwrap();
                write_crate(root, "crates/core", "core", "2024.2.3");
                write_crate(root, "crates/cli", "cli", "2024.2.3");
                fs::write(
                    root.join(".anodizer.yaml"),
                    "project_name: demo\ncrates:\n  - name: core\n    path: crates/core\n    tag_template: \"core-v{{ .Version }}\"\n  - name: cli\n    path: crates/cli\n    tag_template: \"cli-v{{ .Version }}\"\n",
                )
                .unwrap();
            }
        }
        git_init(root);
        git_add_commit(root, "chore: initial");
        run_git(root, &["tag", &format!("{prefix}2024.01.15")]);
        run_git(root, &["tag", "cli-v2024.01.15"]);
        fs::write(root.join("marker"), "1").unwrap();
        git_add_commit(root, "chore: second");
        run_git(root, &["tag", &format!("{prefix}2024.02.03")]);
        run_git(root, &["tag", "cli-v2024.02.03"]);
        fs::write(root.join(touched), "// fixed\n").unwrap();
        git_add_commit(root, "fix: a bug");

        let out = anodizer()
            .current_dir(root)
            .args(["tag", "--dry-run", "--no-push"])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{mode}: {stdout}\n{stderr}");
        if mode == "per-crate" {
            assert!(
                stdout.contains("anodizer-output versions={\"core\":\"2024.2.4\"}"),
                "{mode}: {stdout}\n{stderr}"
            );
            assert!(
                stderr.contains("(dry-run) would create local tag core-v2024.2.4"),
                "{mode}: {stderr}"
            );
        } else {
            assert!(
                stdout.contains("new_tag=v2024.2.4"),
                "{mode}: {stdout}\n{stderr}"
            );
        }
    }
}

/// A two-crate repository with a `[workspace.package].version` of 0.1.0,
/// `core` written as `core_version` and `app` as `app_version`, each crate in
/// its own tag family (`workspaces:` or a flat `crates:` list), both tagged at
/// the version they carry, and one `fix:` commit touching `core`.
fn separately_tagged_beside_a_workspace_version(
    root: &Path,
    workspaces: bool,
    core_version: &str,
    app_version: &str,
) {
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"core\", \"app\"]\nresolver = \"2\"\n[workspace.package]\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    for (name, version) in [("core", core_version), ("app", app_version)] {
        fs::create_dir_all(root.join(format!("{name}/src"))).unwrap();
        fs::write(
            root.join(format!("{name}/Cargo.toml")),
            format!("[package]\nname = \"{name}\"\n{version}\nedition = \"2024\"\n"),
        )
        .unwrap();
        fs::write(root.join(format!("{name}/src/lib.rs")), "").unwrap();
    }
    let crates = |indent: &str| {
        ["core", "app"]
            .iter()
            .map(|n| {
                format!(
                    "{indent}- name: {n}\n{indent}  path: {n}\n{indent}  tag_template: \"{n}-v{{{{ Version }}}}\"\n"
                )
            })
            .collect::<Vec<_>>()
    };
    let yaml = if workspaces {
        let c = crates("      ");
        format!(
            "project_name: proj\nworkspaces:\n  - name: core\n    crates:\n{}  - name: app\n    crates:\n{}",
            c[0], c[1]
        )
    } else {
        format!("project_name: proj\ncrates:\n{}", crates("  ").concat())
    };
    fs::write(root.join(".anodizer.yaml"), yaml).unwrap();
    git_init(root);
    git_add_commit(root, "init");
    run_git(root, &["tag", "core-v0.1.0"]);
    let app_tag = if app_version == INHERITS {
        "app-v0.1.0"
    } else {
        "app-v0.5.0"
    };
    run_git(root, &["tag", app_tag]);
    fs::write(root.join("core/src/lib.rs"), "// fixed\n").unwrap();
    git_add_commit(root, "fix: core thing");
}

fn tag_tree(root: &Path) -> (Vec<String>, Vec<String>) {
    tag_tree_of(root, &["Cargo.toml", "core/Cargo.toml", "app/Cargo.toml"])
}

fn git_head(root: &Path) -> String {
    let out = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(root).args(["rev-parse", "HEAD"]);
            cmd
        },
        "git",
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn tag_tree_of(root: &Path, manifests: &[&str]) -> (Vec<String>, Vec<String>) {
    let out = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(root).args(["tag", "-l"]);
            cmd
        },
        "git",
    );
    let tags = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    let manifests = manifests
        .iter()
        .map(|m| fs::read_to_string(root.join(m)).unwrap())
        .collect();
    (tags, manifests)
}

/// Two crates in separate `workspaces:` groups that both inherit
/// `[workspace.package].version` are refused before any tag exists, by a bare
/// `tag`, by `--crate`, and by each in a dry run: a bump of one would move the
/// other's version with no tag. The line is the one the monorepo page quotes,
/// and nothing is tagged or written. The same two crates in a flat `crates:`
/// list are one release group, so `--crate core` alone is refused with the
/// remedy that list takes, and a bare `tag` bumps both together.
#[test]
fn a_crate_tagged_on_its_own_cadence_that_inherits_the_workspace_version_is_refused() {
    let quoted: Vec<String> =
        anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/monorepo.md")
            .lines()
            .filter_map(|l| l.trim_start().strip_prefix("Error "))
            .map(str::to_string)
            .collect();
    assert_eq!(
        quoted.len(),
        6,
        "the errors the monorepo page quotes: {quoted:?}"
    );
    let refused = |workspaces: bool, args: &[&str]| -> Vec<String> {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        separately_tagged_beside_a_workspace_version(root, workspaces, INHERITS, INHERITS);
        let before = tag_tree(root);
        let out = anodizer()
            .current_dir(root)
            .env("NO_COLOR", "1")
            .args(args)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(2),
            "workspaces={workspaces} {args:?}: {text}"
        );
        assert_eq!(tag_tree(root), before, "workspaces={workspaces} {args:?}");
        text.lines()
            .filter_map(|l| l.trim_start().strip_prefix("Error "))
            .map(str::to_string)
            .collect()
    };
    for args in [
        &["tag"][..],
        &["tag", "--dry-run"],
        &["tag", "--crate", "core"],
        &["tag", "--crate", "core", "--dry-run"],
    ] {
        assert_eq!(refused(true, args), [quoted[0].clone()], "{args:?}");
    }
    let flat = anodizer_core::config::inherited_version_shared_conflict(
        &anodizer_core::config::InheritedManifests {
            member: "core/Cargo.toml".into(),
            workspace: "Cargo.toml".into(),
        },
        "0.1.0",
        &["app"],
        "run `anodizer tag` without --crate",
    );
    for args in [
        &["tag", "--crate", "core"][..],
        &["tag", "--crate", "core", "--dry-run"],
    ] {
        assert_eq!(
            refused(false, args),
            [format!("cannot tag crate 'core' at 0.1.1: {flat}")],
            "{args:?}"
        );
    }

    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    separately_tagged_beside_a_workspace_version(root, false, INHERITS, INHERITS);
    let (ok, out) = run_anodizer(root, &["tag"]);
    assert!(ok, "{out}");
    assert!(out.contains("bumped 2 workspace crates → 0.1.1"), "{out}");
    assert!(
        git_tag_exists(root, "core-v0.1.1") && git_tag_exists(root, "app-v0.1.1"),
        "{out}"
    );
    assert_eq!(read_workspace_package_version(root), "0.1.1");
}

/// A crate tagged on its own cadence that alone inherits
/// `[workspace.package].version` moves that field with its tag, under a
/// `workspaces:` config and a flat `crates:` list, and the sibling writing its
/// own 0.5.0 is not rewritten.
#[test]
fn a_crate_that_alone_inherits_the_workspace_version_moves_it_with_its_tag() {
    for workspaces in [true, false] {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        separately_tagged_beside_a_workspace_version(
            root,
            workspaces,
            INHERITS,
            "version = \"0.5.0\"",
        );
        let (ok, out) = run_anodizer(root, &["tag"]);
        assert!(ok, "workspaces={workspaces}: {out}");
        let (tags, manifests) = tag_tree(root);
        assert_eq!(tags, ["app-v0.5.0", "core-v0.1.0", "core-v0.1.1"], "{out}");
        assert!(
            manifests[0].contains("version = \"0.1.1\""),
            "{}",
            manifests[0]
        );
        assert!(
            manifests[2].contains("version = \"0.5.0\""),
            "{}",
            manifests[2]
        );
    }
}

/// Per-crate templates beside a `[workspace.package].version` tag each crate in
/// its own family: no shared `v*` tag, and `app`'s own 0.5.0 is not rewritten
/// to the shared 0.1.0.
#[test]
fn per_crate_templates_beside_a_workspace_version_tag_each_crate_in_its_own_family() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    separately_tagged_beside_a_workspace_version(
        root,
        false,
        "version = \"0.1.0\"",
        "version = \"0.5.0\"",
    );
    let out = anodizer().current_dir(root).args(["tag"]).output().unwrap();
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{text}");
    let (tags, manifests) = tag_tree(root);
    assert_eq!(tags, ["app-v0.5.0", "core-v0.1.0", "core-v0.1.1"], "{text}");
    assert!(
        manifests[0].contains("version = \"0.1.0\""),
        "{}",
        manifests[0]
    );
    assert!(
        manifests[1].contains("version = \"0.1.1\""),
        "{}",
        manifests[1]
    );
    assert!(
        manifests[2].contains("version = \"0.5.0\""),
        "{}",
        manifests[2]
    );
}

/// A Cargo workspace at `[workspace.package].version = "0.1.0"` whose
/// members are `members` (name, version line), a `.anodizer.yaml` of
/// `config`, committed, tagged with `tags`, then one `fix:` commit on `core`.
fn version_source_repo(
    members: &[(&str, &str)],
    config: &str,
    tags: &[&str],
    message: &str,
) -> TempDir {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let names: Vec<String> = members.iter().map(|(n, _)| format!("\"{n}\"")).collect();
    fs::write(
        root.join("Cargo.toml"),
        format!(
            "[workspace]\nmembers = [{}]\nresolver = \"2\"\n\n[workspace.package]\nversion = \"0.1.0\"\n",
            names.join(", ")
        ),
    )
    .unwrap();
    for (name, version) in members {
        fs::create_dir_all(root.join(name).join("src")).unwrap();
        fs::write(
            root.join(name).join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\n{version}\nedition = \"2021\"\n"),
        )
        .unwrap();
        fs::write(root.join(name).join("src/lib.rs"), "").unwrap();
    }
    fs::write(root.join(".anodizer.yaml"), config).unwrap();
    git_init(root);
    git_add_commit(root, "initial");
    for tag in tags {
        run_git(root, &["tag", tag]);
    }
    fs::write(root.join("core/src/lib.rs"), "// touched\n").unwrap();
    git_add_commit(root, message);
    tmp
}

fn run_anodizer(dir: &Path, args: &[&str]) -> (bool, String) {
    let out = anodizer()
        .current_dir(dir)
        .env("NO_COLOR", "1")
        .args(args)
        .output()
        .unwrap();
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

const INHERITS: &str = "version.workspace = true";

#[test]
fn a_lockstep_workspace_tags_every_family_its_crates_declare_at_the_shared_version() {
    let config = "project_name: proj\ncrates:\n  - name: core\n    path: core\n    tag_template: \"v{{ Version }}\"\n  - name: app\n    path: app\n    tag_template: \"v{{ Version }}\"\n  - name: tools\n    path: tools\n    tag_template: \"tools-v{{ Version }}\"\n";
    for tags in [&["v0.1.0"][..], &["v0.1.0", "tools-v0.1.0"][..]] {
        let tmp = version_source_repo(
            &[("core", INHERITS), ("app", INHERITS), ("tools", INHERITS)],
            config,
            tags,
            "feat: core thing",
        );
        let root = tmp.path();
        let (ok, out) = run_anodizer(root, &["tag"]);
        assert!(ok, "{tags:?}: {out}");
        assert!(git_tag_exists(root, "v0.2.0"), "{tags:?}: {out}");
        assert!(git_tag_exists(root, "tools-v0.2.0"), "{tags:?}: {out}");
        assert_eq!(read_workspace_package_version(root), "0.2.0");

        let (ok, out) = run_anodizer(root, &["check", "config"]);
        assert!(ok, "{out}");
        assert!(
            !out.contains("Warning") && !out.contains("Error"),
            "a lockstep workspace is one version source: {out}"
        );
    }
}

#[test]
fn a_member_writing_its_own_version_is_never_rewritten_in_any_shape() {
    let members = [("core", INHERITS), ("app", "version = \"0.5.0\"")];
    let krate = |name: &str, template: &str| {
        format!("  - name: {name}\n    path: {name}\n    tag_template: \"{template}\"\n")
    };
    let single = format!(
        "project_name: core\ncrates:\n{}",
        krate("core", "v{{ Version }}")
    );
    let lockstep = format!(
        "project_name: core\ncrates:\n{}{}",
        krate("core", "v{{ Version }}"),
        krate("app", "v{{ Version }}")
    );
    let per_crate = format!(
        "project_name: core\ncrates:\n{}{}",
        krate("core", "core-v{{ Version }}"),
        krate("app", "app-v{{ Version }}")
    );

    // single: the shared field moves, the literal member stays.
    let tmp = version_source_repo(&members, &single, &["v0.1.0"], "fix: core thing");
    let (ok, out) = run_anodizer(tmp.path(), &["tag"]);
    assert!(ok, "{out}");
    assert!(git_tag_exists(tmp.path(), "v0.1.1"), "{out}");
    assert_eq!(read_workspace_package_version(tmp.path()), "0.1.1");
    assert_eq!(read_member_version(tmp.path(), "app"), "0.5.0");

    // lockstep: one tag cannot carry both versions, so the run is refused
    // and nothing changes.
    let tmp = version_source_repo(&members, &lockstep, &["v0.1.0"], "fix: core thing");
    let (ok, out) = run_anodizer(tmp.path(), &["tag"]);
    assert!(!ok, "{out}");
    assert!(
        out.contains(
            "crate 'app' (0.5.0) sets its own version but shares the tag prefix 'v' with 'core', \
             which takes [workspace.package].version (0.1.0); one tag can't carry two versions."
        ),
        "{out}"
    );
    assert_eq!(read_workspace_package_version(tmp.path()), "0.1.0");
    assert_eq!(read_member_version(tmp.path(), "app"), "0.5.0");
    assert!(!git_tag_exists(tmp.path(), "v0.1.1"));

    // per-crate: core's bump moves the shared field it alone takes.
    let tmp = version_source_repo(
        &members,
        &per_crate,
        &["core-v0.1.0", "app-v0.5.0"],
        "fix: core thing",
    );
    let (ok, out) = run_anodizer(tmp.path(), &["tag"]);
    assert!(ok, "{out}");
    assert!(
        out.contains("set [workspace.package].version → 0.1.1 in Cargo.toml"),
        "{out}"
    );
    assert!(git_tag_exists(tmp.path(), "core-v0.1.1"), "{out}");
    assert_eq!(read_workspace_package_version(tmp.path()), "0.1.1");
    assert_eq!(read_member_version(tmp.path(), "app"), "0.5.0");
    let status = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(tmp.path()).args(["status", "--porcelain"]);
            cmd
        },
        "git",
    );
    assert_eq!(
        String::from_utf8_lossy(&status.stdout),
        "",
        "the bump commit holds Cargo.toml"
    );
}

#[test]
fn a_crate_tagged_alone_beside_another_crate_taking_the_shared_version_is_refused() {
    let config = "project_name: proj\nworkspaces:\n  - name: core\n    crates:\n      - name: core\n        path: core\n        tag_template: \"core-v{{ Version }}\"\n  - name: cli\n    crates:\n      - name: cli\n        path: cli\n        tag_template: \"cli-v{{ Version }}\"\n";
    let tmp = version_source_repo(
        &[("core", INHERITS), ("cli", INHERITS)],
        config,
        &["core-v0.1.0", "cli-v0.1.0"],
        "fix: core thing",
    );
    let root = tmp.path();
    let shared = anodizer_core::config::inherited_version_shared_conflict(
        &anodizer_core::config::InheritedManifests {
            member: "core/Cargo.toml".into(),
            workspace: "Cargo.toml".into(),
        },
        "0.1.0",
        &["cli"],
        "list them in one `workspaces:` group",
    );
    let (ok, out) = run_anodizer(root, &["tag", "--crate", "core"]);
    assert!(!ok, "{out}");
    assert!(
        out.contains(&format!("cannot tag crate 'core' at 0.1.1: {shared}")),
        "{out}"
    );
    assert_eq!(read_workspace_package_version(root), "0.1.0");
    assert!(!git_tag_exists(root, "core-v0.1.1"));

    // At the version the two share, the tag moves nothing and is made.
    let (ok, out) = run_anodizer(
        root,
        &["tag", "--crate", "core", "--version", "0.1.0", "--dry-run"],
    );
    assert!(ok, "{out}");

    let (_, out) = run_anodizer(root, &["check", "config"]);
    assert!(
        out.contains("crate 'core' is tagged on its own cadence: "),
        "{out}"
    );
}

#[test]
fn check_config_is_silent_for_a_crate_that_alone_takes_the_shared_version() {
    let config = "project_name: proj\nworkspaces:\n  - name: core\n    crates:\n      - name: core\n        path: core\n        tag_template: \"core-v{{ Version }}\"\n  - name: cli\n    crates:\n      - name: cli\n        path: cli\n        tag_template: \"cli-v{{ Version }}\"\n";
    let tmp = version_source_repo(
        &[("core", INHERITS), ("cli", "version = \"0.3.0\"")],
        config,
        &["core-v0.1.0", "cli-v0.3.0"],
        "fix: core thing",
    );
    let (ok, out) = run_anodizer(tmp.path(), &["check", "config"]);
    assert!(ok, "{out}");
    assert!(!out.contains("own cadence"), "{out}");
}

/// A lockstep shape: its name, the config, each member with its manifest,
/// the tag prefix of its first family, and whether the shape is a
/// `workspaces:` group (which refuses `--version`).
type Shape<'a> = (&'a str, String, Members<'a>, &'a str, bool);

/// Each member's name and its `Cargo.toml` body.
type Members<'a> = &'a [(&'a str, &'a str)];

/// A release refusal case: its name, the config, the members, the tags, the
/// tag released, the argument lists run, and the line expected.
type ReleaseCase<'a> = (
    &'a str,
    String,
    Members<'a>,
    &'a [&'a str],
    &'a str,
    Vec<Vec<&'a str>>,
    String,
);

/// The three shapes whose crates share one version under several tag
/// families: a lockstep workspace of two families, of three, and a
/// `workspaces:` group, each configured with `git:` (`extra`, empty for
/// none).
fn shared_version_shapes(extra: &str) -> [Shape<'static>; 3] {
    let crate_entry = |indent: &str, name: &str, template: &str| {
        format!(
            "{indent}- name: {name}\n{indent}  path: {name}\n{indent}  tag_template: \"{template}{{{{ Version }}}}\"\n"
        )
    };
    let two = format!(
        "project_name: proj\n{extra}crates:\n{}{}",
        crate_entry("  ", "core", "v"),
        crate_entry("  ", "tools", "tools-v")
    );
    let three = format!("{two}{}", crate_entry("  ", "app", "app-v"));
    let grouped = format!(
        "project_name: proj\n{extra}workspaces:\n  - name: all\n    crates:\n{}{}",
        crate_entry("      ", "core", "core-v"),
        crate_entry("      ", "tools", "tools-v")
    );
    [
        (
            "two families",
            two,
            &[("core", INHERITS), ("tools", INHERITS)],
            "v",
            false,
        ),
        (
            "three families",
            three,
            &[("core", INHERITS), ("tools", INHERITS), ("app", INHERITS)],
            "v",
            false,
        ),
        (
            "workspaces group",
            grouped,
            &[("core", INHERITS), ("tools", INHERITS)],
            "core-v",
            true,
        ),
    ]
}

/// The refusal of a shared bump to 0.2.0 below `newest` (version
/// `newest_version`), `held` naming where the tag is, and the remedy the
/// shape honours.
fn family_ahead_refusal(newest: &str, newest_version: &str, held: &str, group: bool) -> String {
    format!(
        "cannot tag version 0.2.0: tag family 'tools-v{{{{ Version }}}}' already holds \
         {newest}{held}; set [workspace.package].version above {newest_version}{}",
        if group { "" } else { ", or pass --version" }
    )
}

/// What a clone that has not fetched the family's newest tag says beside it.
const ON_THE_REMOTE_ONLY: &str =
    " on the remote, which this clone has not fetched (git fetch --tags)";

/// A shared bump never cuts a tag below the newest tag of one of its
/// families. In a lockstep workspace of two families, of three, and in a
/// `workspaces:` group whose crates take the one version, a family already
/// holding a tag above the planned version stops `tag` before any write, in
/// a dry run and a real one, naming the planned version, the family, its
/// newest tag and the remedy the shape honours (a `workspaces:` group
/// refuses `--version`, so its line does not name it); `check config` warns
/// the same from the checkout's tags; and each remedy the line names is run
/// and lets the next `tag --dry-run` pass, the raised version then cutting
/// every family above it.
#[test]
fn a_shared_bump_below_a_familys_newest_tag_is_refused_before_any_write() {
    let quoted: Vec<String> =
        anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/monorepo.md")
            .lines()
            .filter_map(|l| l.trim_start().strip_prefix("Error cannot tag version "))
            .map(|l| format!("cannot tag version {l}"))
            .collect();
    assert_eq!(
        quoted,
        [
            family_ahead_refusal("tools-v0.3.0", "0.3.0", "", false),
            family_ahead_refusal("tools-v0.3.0", "0.3.0", "", true)
        ],
        "the lines the monorepo page quotes"
    );
    for (shape, config, members, first, group) in shared_version_shapes("") {
        let mut tags = vec![format!("{first}0.1.0"), "tools-v0.3.0".to_string()];
        if members.len() == 3 {
            tags.push("app-v0.1.0".to_string());
        }
        let tags: Vec<&str> = tags.iter().map(String::as_str).collect();
        let tmp = version_source_repo(members, &config, &tags, "feat: core thing");
        let root = tmp.path();
        let refusal = family_ahead_refusal("tools-v0.3.0", "0.3.0", "", group);
        let warning = format!(
            "tag family 'tools-v{{{{ Version }}}}' already holds tools-v0.3.0, above the shared \
             version 0.1.0: `anodizer tag` refuses a shared bump that does not pass it; set \
             [workspace.package].version above 0.3.0{}",
            if group { "" } else { ", or pass --version" }
        );
        let snapshot = || {
            let (tags, _) = tag_tree_of(root, &[]);
            let manifests: Vec<String> = members
                .iter()
                .map(|(n, _)| format!("{n}/Cargo.toml"))
                .chain(["Cargo.toml".to_string()])
                .map(|m| fs::read_to_string(root.join(m)).unwrap())
                .collect();
            (tags, manifests, git_head(root))
        };
        let before = snapshot();
        for args in [&["tag", "--dry-run"][..], &["tag"][..]] {
            let (ok, out) = run_anodizer(root, args);
            assert!(!ok, "{shape}: {args:?} must refuse:\n{out}");
            assert!(
                out.contains(&refusal),
                "{shape}: {args:?} names the family:\n{out}"
            );
            assert_eq!(snapshot(), before, "{shape}: {args:?} wrote nothing");
        }
        let (ok, out) = run_anodizer(root, &["check", "config"]);
        assert!(ok, "{shape}: check config warns only:\n{out}");
        assert_eq!(
            out.matches(&warning).count(),
            1,
            "{shape}: one warning:\n{out}"
        );

        let (ok, out) = run_anodizer(root, &["tag", "--dry-run", "--version", "0.4.0"]);
        if group {
            assert!(
                !ok,
                "{shape}: --version is refused, so no line names it:\n{out}"
            );
        } else {
            assert!(ok, "{shape}: the --version remedy passes:\n{out}");
            assert!(out.contains("tools-v0.4.0"), "{shape}: {out}");
        }
        assert_eq!(snapshot(), before, "{shape}: the dry runs wrote nothing");

        let manifest = root.join("Cargo.toml");
        let text = fs::read_to_string(&manifest).unwrap();
        fs::write(
            &manifest,
            text.replace("version = \"0.1.0\"", "version = \"0.4.0\""),
        )
        .unwrap();
        git_add_commit(root, "chore: move the shared version past tools");
        let (ok, out) = run_anodizer(root, &["tag", "--dry-run"]);
        assert!(ok, "{shape}: the raised version passes the dry run:\n{out}");
        let (ok, out) = run_anodizer(root, &["tag"]);
        assert!(ok, "{shape}: the remedy tags:\n{out}");
        let remedied = format!("{first}0.4.0");
        assert!(
            git_tag_exists(root, &remedied),
            "{shape}: {remedied} cut:\n{out}"
        );
        assert!(
            git_tag_exists(root, "tools-v0.4.0"),
            "{shape}: tools-v0.4.0 cut:\n{out}"
        );
    }
    for (shape, config, members, first, _) in shared_version_shapes("") {
        a_bump_re_cut_after_its_tags_were_withdrawn_on_the_remote_is_not_refused(
            shape, &config, members, first,
        );
    }
}

/// The tags of 0.2.0 were cut in every family, pushed, then deleted on the
/// remote for a re-cut, and this clone still holds them. The remote's names
/// decide, as they decide the tag the bump starts from: `tag` plans 0.2.0
/// again, no family refuses it as ahead, and `tag` and `check config` name
/// each family's tag held in this clone only in one warning. The bump commit
/// would move HEAD past the tags this clone holds, so the real `tag` stops
/// before any write naming both remedies, the dry run warns `would stop`,
/// and once the withdrawn tags are deleted here the run cuts 0.2.0.
fn a_bump_re_cut_after_its_tags_were_withdrawn_on_the_remote_is_not_refused(
    shape: &str,
    config: &str,
    members: Members<'_>,
    first: &str,
) {
    let families: Vec<String> = members
        .iter()
        .map(|(n, _)| match *n {
            "core" => first.to_string(),
            other => format!("{other}-v"),
        })
        .collect();
    let tags_of = |version: &str| -> Vec<String> {
        families.iter().map(|f| format!("{f}{version}")).collect()
    };
    let released = tags_of("0.1.0");
    let released: Vec<&str> = released.iter().map(String::as_str).collect();
    let tmp = version_source_repo(members, config, &released, "feat: core thing");
    let root = tmp.path();
    let parent = TempDir::new().unwrap();
    let origin = parent.path().join("origin.git");
    run_git(
        parent.path(),
        &["init", "-q", "--bare", "-b", "master", "origin.git"],
    );
    run_git(root, &["remote", "add", "origin", origin.to_str().unwrap()]);
    run_git(root, &["push", "-q", "origin", "master", "--tags"]);
    let withdrawn = tags_of("0.2.0");
    for tag in &withdrawn {
        run_git(root, &["tag", tag]);
    }
    run_git(root, &["push", "-q", "origin", "--tags"]);
    let deletes: Vec<String> = withdrawn
        .iter()
        .map(|t| format!(":refs/tags/{t}"))
        .collect();
    let mut push = vec!["push", "-q", "origin"];
    push.extend(deletes.iter().map(String::as_str));
    run_git(root, &push);

    let warning = |tag: &str| {
        let family = tag.trim_end_matches("0.2.0");
        format!(
            "tag family '{family}{{{{ Version }}}}' holds {tag} in this clone only, not on the \
             remote; the remote's tags decide the shared version, so it is not counted; if it \
             was withdrawn on the remote, delete it here with git tag -d {tag}"
        )
    };
    assert!(
        anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/monorepo.md")
            .lines()
            .any(|l| l == warning("tools-v0.2.0")),
        "the monorepo page quotes the warning a run prints"
    );
    let stop = format!(
        "tag {first}0.2.0 already exists in this clone and the remote 'origin' does not hold \
         it, so the run cannot cut it; if it is a release, push it (git push origin \
         {first}0.2.0); if it was withdrawn, delete it (git tag -d {first}0.2.0)"
    );
    let (ok, out) = run_anodizer(root, &["tag", "--dry-run"]);
    assert!(ok, "{shape}: the dry run warns only:\n{out}");
    assert!(
        out.contains(&format!("{first}0.2.0")),
        "{shape}: 0.2.0 planned again:\n{out}"
    );
    assert!(!out.contains("cannot tag version"), "{shape}:\n{out}");
    assert_eq!(
        out.matches(&format!("would stop: {stop}")).count(),
        2,
        "{shape}: the dry run warns and repeats the stop:\n{out}"
    );
    for tag in &withdrawn {
        assert_eq!(
            out.matches(&warning(tag)).count(),
            1,
            "{shape}: tag names {tag}:\n{out}"
        );
    }
    let head = git_head(root);
    let out = anodizer()
        .current_dir(root)
        .env("NO_COLOR", "1")
        .args(["tag"])
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.status.code(), Some(2), "{shape}: tag stops:\n{text}");
    assert!(
        text.contains(&stop),
        "{shape}: names both remedies:\n{text}"
    );
    assert_eq!(git_head(root), head, "{shape}: no bump commit");
    assert_eq!(
        read_workspace_package_version(root),
        "0.1.0",
        "{shape}: nothing written"
    );
    let (ok, out) = run_anodizer(root, &["check", "config"]);
    assert!(ok, "{shape}: check config warns only:\n{out}");
    assert!(!out.contains("already holds"), "{shape}:\n{out}");
    for tag in &withdrawn[1..] {
        assert_eq!(
            out.matches(&warning(tag)).count(),
            1,
            "{shape}: check config names {tag}:\n{out}"
        );
    }
    for tag in &withdrawn {
        run_git(root, &["tag", "-d", tag]);
    }
    let (ok, out) = run_anodizer(root, &["tag"]);
    assert!(
        ok,
        "{shape}: the re-cut runs once the tags are deleted:\n{out}"
    );
    for tag in &withdrawn {
        assert!(git_tag_exists(root, tag), "{shape}: {tag} cut:\n{out}");
    }
    assert_ne!(git_head(root), head, "{shape}: the bump commit is made");
}

/// Crates tagged on their own cadence: core's 0.2.0 tag was pushed, then
/// deleted on the remote for a re-cut, and this clone still holds it. Change
/// detection reads the remote's names as the bump base does, so `tag` sees
/// core changed since core-v0.1.0 and plans core-v0.2.0 again. The bump
/// commit would move HEAD past the tag this clone holds, so the real run
/// stops before any write and the dry run warns `would stop`; once the tag
/// is deleted here, the run cuts it.
#[test]
fn a_per_crate_re_cut_after_its_tag_was_withdrawn_on_the_remote_plans_the_same_version() {
    let config = "project_name: proj\ncrates:\n  - name: core\n    path: core\n    tag_template: \"core-v{{ Version }}\"\n  - name: app\n    path: app\n    tag_template: \"app-v{{ Version }}\"\n";
    let tmp = version_source_repo(
        &[
            ("core", "version = \"0.1.0\""),
            ("app", "version = \"0.1.0\""),
        ],
        config,
        &["core-v0.1.0", "app-v0.1.0"],
        "feat: core thing",
    );
    let root = tmp.path();
    let parent = TempDir::new().unwrap();
    run_git(
        parent.path(),
        &["init", "-q", "--bare", "-b", "master", "origin.git"],
    );
    let origin = parent.path().join("origin.git");
    run_git(root, &["remote", "add", "origin", origin.to_str().unwrap()]);
    run_git(root, &["push", "-q", "origin", "master", "--tags"]);
    run_git(root, &["tag", "core-v0.2.0"]);
    run_git(root, &["push", "-q", "origin", "core-v0.2.0"]);
    run_git(root, &["push", "-q", "origin", ":refs/tags/core-v0.2.0"]);

    let (ok, out) = run_anodizer(root, &["tag", "--dry-run"]);
    assert!(ok, "{out}");
    assert!(
        out.contains("core-v0.2.0"),
        "core-v0.2.0 planned again:\n{out}"
    );
    assert!(!out.contains("no changes since core-v"), "{out}");
    assert!(
        out.contains(&format!("would stop: {}", unpushed_stop("core-v0.2.0"))),
        "{out}"
    );
    let head = git_head(root);
    let (code, out) = run_anodizer_code(root, &["tag"]);
    assert_eq!(code, Some(2), "{out}");
    assert!(out.contains(&unpushed_stop("core-v0.2.0")), "{out}");
    assert_eq!(git_head(root), head, "no bump commit");
    run_git(root, &["tag", "-d", "core-v0.2.0"]);
    let (ok, out) = run_anodizer(root, &["tag"]);
    assert!(ok, "{out}");
    assert!(git_tag_exists(root, "core-v0.2.0"), "{out}");
}

/// The refusal for a tag this clone holds that `origin` does not.
fn unpushed_stop(tag: &str) -> String {
    unpushed_stop_on(tag, "origin")
}

/// The refusal for a tag this clone holds that `remote` does not.
fn unpushed_stop_on(tag: &str, remote: &str) -> String {
    format!(
        "tag {tag} already exists in this clone and the remote '{remote}' does not hold it, so \
         the run cannot cut it; if it is a release, push it (git push {remote} {tag}); if it was \
         withdrawn, delete it (git tag -d {tag})"
    )
}

/// One config mode of the unpushed-tag fixtures: the shape, its config, its
/// members, the tags released and pushed, and the tag the run would cut.
type UnpushedCase = (
    &'static str,
    String,
    Vec<(&'static str, &'static str)>,
    Vec<&'static str>,
    &'static str,
);

/// The four config modes of the unpushed-tag fixtures, each with `extra`
/// added at the top level.
fn unpushed_tag_cases(extra: &str) -> Vec<UnpushedCase> {
    let lit = "version = \"0.1.0\"";
    let single = format!(
        "project_name: proj\n{extra}crates:\n  - name: core\n    path: core\n    tag_template: \"v{{{{ Version }}}}\"\n"
    );
    let per_crate = format!(
        "project_name: proj\n{extra}crates:\n  - name: core\n    path: core\n    tag_template: \"core-v{{{{ Version }}}}\"\n  - name: app\n    path: app\n    tag_template: \"app-v{{{{ Version }}}}\"\n"
    );
    let [two, _, grouped] = shared_version_shapes(extra);
    vec![
        (
            "single crate",
            single,
            vec![("core", lit)],
            vec!["v0.1.0"],
            "v0.2.0",
        ),
        (
            "lockstep",
            two.1.clone(),
            two.2.to_vec(),
            vec!["v0.1.0", "tools-v0.1.0"],
            "tools-v0.2.0",
        ),
        (
            "per-crate",
            per_crate,
            vec![("core", lit), ("app", lit)],
            vec!["core-v0.1.0", "app-v0.1.0"],
            "core-v0.2.0",
        ),
        (
            "workspaces group",
            grouped.1.clone(),
            grouped.2.to_vec(),
            vec!["core-v0.1.0", "tools-v0.1.0"],
            "tools-v0.2.0",
        ),
    ]
}

/// The release remote is the remote naming the release repository on the
/// release forge's host, not any remote with the same owner and name. A
/// `mirror` on another host holds the unpushed tag; `upstream`, on the host
/// the config's forge names (github.com, an Enterprise host through
/// `github_urls`, gitlab.com, a Gitea host through `gitea_urls`), does not.
/// `tag --dry-run` lists `upstream` and stops naming it, and once the tag
/// is pushed there the stop is gone, in every config mode.
#[test]
fn the_release_remote_is_told_by_its_host_as_well_as_its_name_in_every_config_mode() {
    let hosts = [
        (
            "github.com",
            "release:\n  github: { owner: o, name: proj }\n",
            "https://github.com/o/proj.git",
            "https://gitlab.com/o/proj.git",
        ),
        (
            "an Enterprise host",
            "github_urls:\n  api: \"https://ghe.example.com/api/v3/\"\n  download: \"https://ghe.example.com\"\nrelease:\n  github: { owner: o, name: proj }\n",
            "https://ghe.example.com/o/proj.git",
            "https://github.com/o/proj.git",
        ),
        (
            "gitlab.com",
            "release:\n  gitlab: { owner: o, name: proj }\n",
            "https://gitlab.com/o/proj.git",
            "https://github.com/o/proj.git",
        ),
        (
            "a Gitea host",
            "gitea_urls:\n  api: \"https://gitea.example.com/api/v1/\"\n  download: \"https://gitea.example.com\"\nrelease:\n  gitea: { owner: o, name: proj }\n",
            "https://gitea.example.com/o/proj.git",
            "https://github.com/o/proj.git",
        ),
    ];
    for (host, block, upstream_url, mirror_url) in hosts {
        for (shape, config, members, released, stale) in unpushed_tag_cases(block) {
            let tmp = version_source_repo(&members, &config, &released, "feat: core thing");
            let root = tmp.path();
            let parent = TempDir::new().unwrap();
            for (remote, url) in [("mirror", mirror_url), ("upstream", upstream_url)] {
                let bare = format!("{remote}.git");
                run_git(
                    parent.path(),
                    &["init", "-q", "--bare", "-b", "master", &bare],
                );
                run_git(root, &["remote", "add", remote, url]);
                run_git(
                    root,
                    &[
                        "config",
                        &format!("url.{}.insteadOf", parent.path().join(&bare).display()),
                        url,
                    ],
                );
                run_git(root, &["push", "-q", remote, "master", "--tags"]);
            }
            run_git(root, &["tag", stale, "HEAD~1"]);
            run_git(root, &["push", "-q", "mirror", stale]);

            let (ok, out) = run_anodizer(root, &["tag", "--dry-run"]);
            assert!(ok, "{host}, {shape}: the dry run warns only:\n{out}");
            assert_eq!(
                out.matches(&format!(
                    "would stop: {}",
                    unpushed_stop_on(stale, "upstream")
                ))
                .count(),
                2,
                "{host}, {shape}: upstream is the release remote:\n{out}"
            );
            run_git(root, &["push", "-q", "upstream", stale]);
            let (_, out) = run_anodizer_code(root, &["tag", "--dry-run"]);
            assert!(
                !out.contains("would stop: tag "),
                "{host}, {shape}: a tag upstream holds stops nothing:\n{out}"
            );
        }
    }
}

fn run_anodizer_code(dir: &Path, args: &[&str]) -> (Option<i32>, String) {
    let out = anodizer()
        .current_dir(dir)
        .env("NO_COLOR", "1")
        .args(args)
        .output()
        .unwrap();
    (
        out.status.code(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

/// A tag the run would cut that this clone already holds on an older commit,
/// and that the listed remote does not hold, stops the run before any write
/// in a single crate, a lockstep pair, per-crate tags and a `workspaces:`
/// group: the real `tag` exits 2 naming both remedies with no bump commit,
/// the dry run warns `would stop`, and pushing the tag (a release this clone
/// made and never pushed) turns the run into a family that already holds
/// the version.
#[test]
fn an_unpushed_tag_on_an_older_commit_stops_tag_before_any_write_in_every_config_mode() {
    let cases = unpushed_tag_cases("");
    for (shape, config, members, released, stale) in cases {
        let tmp = version_source_repo(&members, &config, &released, "feat: core thing");
        let root = tmp.path();
        let parent = TempDir::new().unwrap();
        run_git(
            parent.path(),
            &["init", "-q", "--bare", "-b", "master", "origin.git"],
        );
        let origin = parent.path().join("origin.git");
        run_git(root, &["remote", "add", "origin", origin.to_str().unwrap()]);
        run_git(root, &["push", "-q", "origin", "master", "--tags"]);
        run_git(root, &["tag", stale, "HEAD~1"]);
        let head = git_head(root);

        let (ok, out) = run_anodizer(root, &["tag", "--dry-run"]);
        assert!(ok, "{shape}: the dry run warns only:\n{out}");
        assert_eq!(
            out.matches(&format!("would stop: {}", unpushed_stop(stale)))
                .count(),
            2,
            "{shape}: warned and repeated:\n{out}"
        );
        let (code, out) = run_anodizer_code(root, &["tag"]);
        assert_eq!(code, Some(2), "{shape}: tag stops:\n{out}");
        assert!(out.contains(&unpushed_stop(stale)), "{shape}:\n{out}");
        assert!(
            !out.contains("updated "),
            "{shape}: nothing written:\n{out}"
        );
        assert_eq!(git_head(root), head, "{shape}: no bump commit");
        let status = anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("git");
                cmd.current_dir(root).args(["status", "--porcelain"]);
                cmd
            },
            "git",
        );
        let porcelain = String::from_utf8_lossy(&status.stdout);
        assert!(porcelain.is_empty(), "{shape}: clean tree: {porcelain}");

        run_git(root, &["push", "-q", "origin", stale]);
        let (_, out) = run_anodizer_code(root, &["tag", "--dry-run"]);
        assert!(
            !out.contains(&unpushed_stop(stale)),
            "{shape}: a pushed tag is the remote's:\n{out}"
        );
    }
}

/// A remote `anodizer tag` cannot list stops a real run before any write,
/// with a transient exit, since a tag only the remote holds would not be
/// counted; a remote that refuses for good (no repository at the address)
/// stops at its first answer, naming `--push-remote`, which lists another
/// remote and goes on; a dry run reads the clone's tags and warns once, and
/// `release --dry-run --all` lists the remote once and says so once, in a
/// single crate, a lockstep pair, per-crate tags and a `workspaces:` group.
#[test]
fn an_unlistable_remote_stops_tag_before_any_write_in_every_config_mode() {
    const UNREADABLE: &str = "could not list tags on remote 'origin' (";
    for (shape, config, members, released, _) in unpushed_tag_cases("") {
        let tmp = version_source_repo(&members, &config, &released, "feat: core thing");
        let root = tmp.path();
        let parent = TempDir::new().unwrap();
        let gone = parent.path().join("gone.git");
        run_git(root, &["remote", "add", "origin", gone.to_str().unwrap()]);
        let head = git_head(root);
        let manifests: Vec<String> = std::iter::once("Cargo.toml".to_string())
            .chain(members.iter().map(|(m, _)| format!("{m}/Cargo.toml")))
            .collect();
        let manifests: Vec<&str> = manifests.iter().map(String::as_str).collect();
        let tree = tag_tree_of(root, &manifests);

        let (ok, out) = run_anodizer(root, &["tag", "--dry-run"]);
        assert!(ok, "{shape}: the dry run reads the clone's tags:\n{out}");
        assert_eq!(
            out.matches(UNREADABLE).count(),
            1,
            "{shape}: warned once:\n{out}"
        );

        let started = std::time::Instant::now();
        let (code, out) = run_anodizer_code(root, &["tag"]);
        assert_eq!(code, Some(1), "{shape}: a transient stop:\n{out}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(4),
            "{shape}: a refusal is not retried ({:?}):\n{out}",
            started.elapsed()
        );
        assert!(
            out.contains(UNREADABLE)
                && out.contains("nothing was written")
                && out.contains(anodizer_core::git::RemoteTags::TAG_REMEDY)
                && !out.contains("attempt 2/"),
            "{shape}:\n{out}"
        );
        assert!(
            !out.contains("updated "),
            "{shape}: nothing written:\n{out}"
        );
        assert_eq!(git_head(root), head, "{shape}: no bump commit");
        assert_eq!(
            tag_tree_of(root, &manifests),
            tree,
            "{shape}: no tag, no writeback"
        );

        // git's own words sit in the parentheses and may span lines.
        let tail = &out[out
            .find("); nothing was written")
            .expect("the refusal's tail")..];
        let tail = tail.lines().next().unwrap();
        let page = anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/monorepo.md");
        assert!(
            page.contains(&format!("{UNREADABLE}\u{2026}{tail}\n")),
            "{shape}: monorepo.md quotes the refusal ending {tail:?}"
        );

        let (ok, out) = run_anodizer(root, &["release", "--dry-run", "--all", "-v"]);
        assert!(ok, "{shape}: release --all:\n{out}");
        assert_eq!(
            out.matches(UNREADABLE).count(),
            1,
            "{shape}: listed once, said once:\n{out}"
        );

        let (_, out) = run_anodizer(root, &["check", "config"]);
        assert_eq!(
            out.matches(UNREADABLE).count(),
            1,
            "{shape}: check config says it once:\n{out}"
        );

        run_git(
            parent.path(),
            &["init", "-q", "--bare", "-b", "master", "up.git"],
        );
        let up = parent.path().join("up.git");
        run_git(root, &["remote", "add", "up", up.to_str().unwrap()]);
        run_git(root, &["push", "-q", "up", "master", "--tags"]);
        let (ok, out) = run_anodizer(root, &["tag", "--push-remote", "up"]);
        assert!(ok, "{shape}: --push-remote lists another remote:\n{out}");
        assert!(!out.contains(UNREADABLE), "{shape}:\n{out}");
        assert!(
            tag_tree_of(root, &manifests).0.len() > tree.0.len(),
            "{shape}: the tag is cut:\n{out}"
        );
    }
}

/// A real `anodizer bump` reads the remote as a real `tag` does: a remote
/// that cannot be listed is asked again and then stops the run before any
/// write, with a transient exit; a refusal for good stops at its first
/// answer naming a level or a version, which reads no remote and goes on;
/// `bump --dry-run` reads the clone's tags and warns once at the default
/// level, in a single crate, a lockstep pair, per-crate tags and a
/// `workspaces:` group.
#[test]
fn an_unlistable_remote_stops_bump_before_any_write_in_every_config_mode() {
    const UNREADABLE: &str = "could not list tags on remote 'origin' (";
    for (shape, config, members, released, _) in unpushed_tag_cases("") {
        let tmp = version_source_repo(&members, &config, &released, "feat: core thing");
        let root = tmp.path();
        let parent = TempDir::new().unwrap();
        let gone = parent.path().join("gone.git");
        run_git(root, &["remote", "add", "origin", gone.to_str().unwrap()]);
        let head = git_head(root);
        let manifests: Vec<String> = std::iter::once("Cargo.toml".to_string())
            .chain(members.iter().map(|(m, _)| format!("{m}/Cargo.toml")))
            .collect();
        let manifests: Vec<&str> = manifests.iter().map(String::as_str).collect();
        let tree = tag_tree_of(root, &manifests);

        let (ok, out) = run_anodizer(root, &["bump", "--workspace", "--dry-run"]);
        assert!(ok, "{shape}: the dry run reads the clone's tags:\n{out}");
        assert_eq!(
            out.matches(UNREADABLE).count(),
            1,
            "{shape}: warned once:\n{out}"
        );

        let started = std::time::Instant::now();
        let (code, out) = run_anodizer_code(root, &["bump", "--workspace"]);
        assert_eq!(code, Some(1), "{shape}: a transient stop:\n{out}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(4),
            "{shape}: a refusal is not retried ({:?}):\n{out}",
            started.elapsed()
        );
        assert!(
            out.contains(UNREADABLE)
                && out.contains("nothing was written")
                && out.contains(anodizer_core::git::RemoteTags::BUMP_REMEDY)
                && !out.contains("attempt 2/"),
            "{shape}:\n{out}"
        );
        assert_eq!(git_head(root), head, "{shape}: no commit");
        assert_eq!(
            tag_tree_of(root, &manifests),
            tree,
            "{shape}: no manifest written"
        );
        let tail = &out[out
            .find("); nothing was written")
            .expect("the refusal's tail")..];
        let tail = tail.lines().next().unwrap();
        let page = anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/monorepo.md");
        assert!(
            page.contains(&format!("{UNREADABLE}\u{2026}{tail}\n")),
            "{shape}: monorepo.md quotes the refusal ending {tail:?}"
        );

        let (ok, out) = run_anodizer(root, &["bump", "patch", "--workspace"]);
        assert!(ok, "{shape}: a named level reads no remote:\n{out}");
        assert!(!out.contains(UNREADABLE), "{shape}:\n{out}");
        assert_ne!(
            tag_tree_of(root, &manifests),
            tree,
            "{shape}: the level is written"
        );
    }
}

/// A release repository no remote names leaves `origin` standing in, and
/// `tag` says so once at the default level, naming the repository and
/// `--push-remote`; a release rehearsal says it at verbose level only.
#[test]
fn a_release_repository_no_remote_names_is_named_once_in_every_config_mode() {
    const FALLBACK: &str = "no remote names the release repository acme/proj (github.com), so tags are read from 'origin'";
    let extra = "release:\n  github: { owner: acme, name: proj }\n";
    for (shape, config, members, released, _) in unpushed_tag_cases(extra) {
        let tmp = version_source_repo(&members, &config, &released, "feat: core thing");
        let root = tmp.path();
        let parent = TempDir::new().unwrap();
        run_git(
            parent.path(),
            &["init", "-q", "--bare", "-b", "master", "origin.git"],
        );
        let origin = parent.path().join("origin.git");
        run_git(root, &["remote", "add", "origin", origin.to_str().unwrap()]);
        run_git(root, &["push", "-q", "origin", "master", "--tags"]);

        let (ok, out) = run_anodizer(root, &["tag", "--dry-run"]);
        assert!(ok, "{shape}: tag --dry-run:\n{out}");
        assert_eq!(
            out.matches(FALLBACK).count(),
            1,
            "{shape}: named once:\n{out}"
        );
        let line = out.lines().find(|l| l.contains(FALLBACK)).unwrap();
        let line = &line[line.find(FALLBACK).unwrap()..];
        let page = anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/monorepo.md");
        assert!(
            page.contains(&format!("{}\n", line.replace("acme/proj", "acme/widget"))),
            "{shape}: monorepo.md quotes {line:?}"
        );

        let (ok, out) = run_anodizer(root, &["release", "--dry-run", "--all"]);
        assert!(ok, "{shape}: release --all:\n{out}");
        assert!(
            !out.contains(FALLBACK),
            "{shape}: verbose only on a rehearsal:\n{out}"
        );
        let (ok, out) = run_anodizer(root, &["release", "--dry-run", "--all", "-v"]);
        assert!(ok, "{shape}: release --all -v:\n{out}");
        assert_eq!(out.matches(FALLBACK).count(), 1, "{shape}: once:\n{out}");

        let (_, out) = run_anodizer(root, &["check", "config"]);
        assert_eq!(
            out.matches(FALLBACK).count(),
            1,
            "{shape}: check config says it once:\n{out}"
        );
    }
}

/// A tag this clone holds that the listed remote does not (withdrawn there
/// for a re-cut, or never pushed) is the base of neither a snapshot's
/// version nor `release --all`'s change detection, in a single crate, a
/// lockstep pair, per-crate tags and a `workspaces:` group: the snapshot
/// counts from 0.1.0 and each crate's change is read since the tag the
/// remote holds.
#[test]
fn a_tag_the_remote_does_not_hold_is_no_release_base_in_every_config_mode() {
    for (shape, config, members, released, stale) in unpushed_tag_cases("") {
        let tmp = version_source_repo(&members, &config, &released, "feat: core thing");
        let root = tmp.path();
        let parent = TempDir::new().unwrap();
        run_git(
            parent.path(),
            &["init", "-q", "--bare", "-b", "master", "origin.git"],
        );
        let origin = parent.path().join("origin.git");
        run_git(root, &["remote", "add", "origin", origin.to_str().unwrap()]);
        run_git(root, &["push", "-q", "origin", "master", "--tags"]);
        run_git(root, &["tag", stale, "HEAD~1"]);

        let (ok, out) = run_anodizer(root, &["release", "--dry-run", "--snapshot", "-v"]);
        assert!(ok, "{shape}: snapshot:\n{out}");
        assert!(
            out.contains("0.1.0-SNAPSHOT-") && !out.contains("0.2.0-SNAPSHOT-"),
            "{shape}: the snapshot counts from the remote's tag:\n{out}"
        );

        let (ok, out) = run_anodizer(root, &["release", "--dry-run", "--all", "-v"]);
        assert!(ok, "{shape}: release --all:\n{out}");
        let base = stale.replace("0.2.0", "0.1.0");
        assert!(
            out.contains(&format!("since {base}\n")) && !out.contains(&format!("since {stale}")),
            "{shape}: change detection reads since {base}:\n{out}"
        );
    }
}

/// Every reader of a tag family's newest tag lists the remote the
/// repository releases from: the remote whose URL names the repository the
/// release publishes to, here `upstream` (reached through
/// `url.<path>.insteadOf`), while `origin` is a fork that never held the
/// family's newest tag. `tag` and `check config` read `upstream` and refuse
/// or warn on the tag it holds; `--push-remote origin` plans from the fork,
/// which holds none, in each shape.
#[test]
fn the_newest_tag_readers_list_the_remote_the_release_publishes_to() {
    let release = "release:\n  github: { owner: o, name: proj }\n";
    for (shape, config, members, first, group) in shared_version_shapes(release) {
        let first_tag = format!("{first}0.1.0");
        let mut tags = vec![first_tag.as_str()];
        if members.len() == 3 {
            tags.push("app-v0.1.0");
        }
        let tmp = version_source_repo(members, &config, &tags, "feat: core thing");
        let root = tmp.path();
        let parent = TempDir::new().unwrap();
        for bare in ["fork.git", "upstream.git"] {
            run_git(
                parent.path(),
                &["init", "-q", "--bare", "-b", "master", bare],
            );
        }
        let upstream = parent.path().join("upstream.git");
        let fork = parent.path().join("fork.git");
        run_git(root, &["remote", "add", "origin", fork.to_str().unwrap()]);
        run_git(
            root,
            &["remote", "add", "upstream", "https://github.com/o/proj.git"],
        );
        run_git(
            root,
            &[
                "config",
                &format!("url.{}.insteadOf", upstream.display()),
                "https://github.com/o/proj.git",
            ],
        );
        for remote in ["origin", "upstream"] {
            run_git(root, &["push", "-q", remote, "master", "--tags"]);
        }
        run_git(root, &["tag", "tools-v0.3.0"]);
        run_git(root, &["push", "-q", "upstream", "tools-v0.3.0"]);
        run_git(root, &["tag", "-d", "tools-v0.3.0"]);

        let (ok, out) = run_anodizer(root, &["tag", "--dry-run"]);
        assert!(!ok, "{shape}: upstream's newer tag refuses:\n{out}");
        assert!(
            out.contains(&family_ahead_refusal(
                "tools-v0.3.0",
                "0.3.0",
                ON_THE_REMOTE_ONLY,
                group
            )),
            "{shape}: read from upstream:\n{out}"
        );
        let (ok, out) = run_anodizer(root, &["check", "config"]);
        assert!(ok, "{shape}: {out}");
        assert!(
            out.contains("already holds tools-v0.3.0 on the remote"),
            "{shape}: check config reads upstream:\n{out}"
        );
        let (ok, out) = run_anodizer(root, &["tag", "--dry-run", "--push-remote", "origin"]);
        assert!(ok, "{shape}: the fork holds no newer tag:\n{out}");
    }
}

/// A family's newest tag is its highest version tag, prereleases included,
/// whatever `git.tag_sort` says. A `tools-v0.3.0-rc.1` above the planned
/// 0.2.0, beside a `tools-v0.1.0` tagged later, stops `tag` under the
/// default sort, `smartsemver` (whose bump base skips prereleases) and
/// `-version:creatordate` (which puts the later tag first), in each shape.
#[test]
fn a_familys_highest_tag_is_read_whatever_the_tag_sort() {
    for sort in ["", "smartsemver", "-version:creatordate"] {
        let extra = if sort.is_empty() {
            String::new()
        } else {
            format!("git:\n  tag_sort: \"{sort}\"\n")
        };
        for (shape, config, members, first, group) in shared_version_shapes(&extra) {
            let first_tag = format!("{first}0.1.0");
            let mut tags = vec![first_tag.as_str(), "tools-v0.3.0-rc.1"];
            if members.len() == 3 {
                tags.push("app-v0.1.0");
            }
            let tmp = version_source_repo(members, &config, &tags, "feat: core thing");
            let root = tmp.path();
            let later = anodizer_core::test_helpers::output_with_spawn_retry(
                || {
                    let mut cmd = Command::new("git");
                    cmd.current_dir(root)
                        .env("GIT_COMMITTER_DATE", "2030-01-01T00:00:00Z")
                        .args(["tag", "-a", "-m", "later", "tools-v0.1.0"]);
                    cmd
                },
                "git",
            );
            assert!(later.status.success(), "{shape}: tag tools-v0.1.0");
            let refusal = family_ahead_refusal("tools-v0.3.0-rc.1", "0.3.0-rc.1", "", group);
            for args in [&["tag", "--dry-run"][..], &["tag"][..]] {
                let (ok, out) = run_anodizer(root, args);
                assert!(!ok, "{shape}, sort '{sort}': {args:?} must refuse:\n{out}");
                assert!(
                    out.contains(&refusal),
                    "{shape}, sort '{sort}': {args:?}:\n{out}"
                );
            }
        }
    }
}

/// A clone fetched without the family's newest tag still refuses the bump:
/// `tag` lists the remote's tags, and the family's newest is read from that
/// listing. The line says the tag is on the remote only and names the fetch;
/// after `git fetch --tags` the same refusal names the tag as fetched, in
/// each shape.
#[test]
fn a_familys_newest_tag_on_the_remote_only_is_refused_and_named() {
    for (shape, config, members, first, group) in shared_version_shapes("") {
        let first_tag = format!("{first}0.1.0");
        let mut tags = vec![first_tag.as_str(), "tools-v0.3.0"];
        if members.len() == 3 {
            tags.push("app-v0.1.0");
        }
        let origin = version_source_repo(members, &config, &tags, "feat: core thing");
        let parent = TempDir::new().unwrap();
        let clone = parent.path().join("clone");
        run_git(
            parent.path(),
            &[
                "clone",
                "-q",
                "--no-tags",
                origin.path().to_str().unwrap(),
                "clone",
            ],
        );
        run_git(
            &clone,
            &["fetch", "-q", "--no-tags", "origin", "tag", &first_tag],
        );
        assert!(
            !git_tag_exists(&clone, "tools-v0.3.0"),
            "{shape}: unfetched"
        );
        let (ok, out) = run_anodizer(&clone, &["tag", "--dry-run"]);
        assert!(!ok, "{shape}: the remote's newer tag refuses:\n{out}");
        assert!(
            out.contains(&family_ahead_refusal(
                "tools-v0.3.0",
                "0.3.0",
                ON_THE_REMOTE_ONLY,
                group
            )),
            "{shape}: names the remote's tag and the fetch:\n{out}"
        );
        assert!(
            !git_tag_exists(&clone, "tools-v0.2.0"),
            "{shape}: no tag cut"
        );

        run_git(&clone, &["fetch", "-q", "--tags"]);
        let (ok, out) = run_anodizer(&clone, &["tag", "--dry-run"]);
        assert!(!ok, "{shape}: still refused once fetched:\n{out}");
        assert!(
            out.contains(&family_ahead_refusal("tools-v0.3.0", "0.3.0", "", group)),
            "{shape}: the fetched tag is named as held:\n{out}"
        );
    }
}

/// A tag made by hand for a crate that takes `[workspace.package].version`,
/// whose version the shared field does not carry, is refused by `release`
/// before any stage, in a dry run and a real one. In every config mode the
/// line names the tagged version and the other crates that take the shared
/// version, read from the whole config, so `--crate` and `--workspace` name
/// the same crates. The per-crate line is the one the monorepo page quotes.
#[test]
fn a_hand_made_tag_the_shared_version_does_not_carry_is_refused_by_release() {
    let quoted: Vec<String> =
        anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/monorepo.md")
            .lines()
            .filter_map(|l| l.trim_start().strip_prefix("Error cannot release crate "))
            .map(|l| format!("cannot release crate {l}"))
            .collect();
    let release = "    release:\n      github: { owner: o, name: proj }\n";
    let grouped = "project_name: proj\nworkspaces:\n  - name: wcore\n    crates:\n      - name: core\n        path: core\n        tag_template: \"core-v{{ Version }}\"\n        release:\n          github: { owner: o, name: proj }\n  - name: wapp\n    crates:\n      - name: app\n        path: app\n        tag_template: \"app-v{{ Version }}\"\n"
        .to_string();
    let per_crate = format!(
        "project_name: proj\ncrates:\n  - name: core\n    path: core\n    tag_template: \"core-v{{{{ Version }}}}\"\n{release}  - name: app\n    path: app\n    tag_template: \"app-v{{{{ Version }}}}\"\n{release}"
    );
    let lockstep = format!(
        "project_name: proj\ncrates:\n  - name: core\n    path: core\n    tag_template: \"v{{{{ Version }}}}\"\n{release}  - name: app\n    path: app\n    tag_template: \"v{{{{ Version }}}}\"\n"
    );
    let single = format!(
        "project_name: proj\ncrates:\n  - name: core\n    path: core\n    tag_template: \"v{{{{ Version }}}}\"\n{release}"
    );
    let grouped_lockstep = "project_name: proj\nworkspaces:\n  - name: all\n    crates:\n      - name: core\n        path: core\n        tag_template: \"v{{ Version }}\"\n        release:\n          github: { owner: o, name: proj }\n      - name: app\n        path: app\n        tag_template: \"v{{ Version }}\"\n"
        .to_string();
    let line = |tag: &str, tagged: &str, moves: &str| {
        format!(
            "cannot release crate 'core' at {tagged} from tag {tag}: tag {tag} does not carry \
             [workspace.package].version 0.1.0 in Cargo.toml, which core/Cargo.toml builds through \
             `version.workspace = true`; set [workspace.package].version to {tagged}{moves}, or \
             release the tag carrying 0.1.0"
        )
    };
    let app_too = " (it moves crate 'app''s version too)";
    let skip = "--skip=sign,sbom,preflight,archive,checksum";
    let cases: [ReleaseCase<'_>; 5] = [
        (
            "workspaces groups",
            grouped,
            &[("core", INHERITS), ("app", INHERITS)],
            &["core-v0.1.0", "app-v0.1.0"],
            "core-v0.1.1",
            vec![
                vec!["release", "--crate", "core", "--dry-run", skip],
                vec!["release", "--workspace", "wcore", "--dry-run", skip],
                vec!["release", "--crate", "core", skip],
            ],
            line("core-v0.1.1", "0.1.1", app_too),
        ),
        (
            "per-crate, lone inheritor",
            per_crate,
            &[("core", INHERITS), ("app", "version = \"0.5.0\"")],
            &["core-v0.1.0", "app-v0.5.0"],
            "core-v0.1.1",
            vec![
                vec!["release", "--crate", "core", "--dry-run", skip],
                vec!["release", "--crate", "core", skip],
            ],
            line("core-v0.1.1", "0.1.1", ""),
        ),
        (
            "lockstep",
            lockstep,
            &[("core", INHERITS), ("app", INHERITS)],
            &["v0.1.0"],
            "v0.2.0",
            vec![vec!["release", "--dry-run", skip], vec!["release", skip]],
            line("v0.2.0", "0.2.0", app_too),
        ),
        (
            "workspaces lockstep",
            grouped_lockstep,
            &[("core", INHERITS), ("app", INHERITS)],
            &["v0.1.0"],
            "v0.2.0",
            vec![vec!["release", "--dry-run", skip], vec!["release", skip]],
            line("v0.2.0", "0.2.0", app_too),
        ),
        (
            "single crate",
            single,
            &[("core", INHERITS)],
            &["v0.1.0"],
            "v0.2.0",
            vec![vec!["release", "--dry-run", skip], vec!["release", skip]],
            line("v0.2.0", "0.2.0", ""),
        ),
    ];
    assert_eq!(
        quoted,
        [cases[0].6.clone()],
        "the line the monorepo page quotes"
    );
    for (shape, config, members, tags, hand_tag, runs, expected) in &cases {
        let tmp = version_source_repo(members, config, tags, "fix: core thing");
        let root = tmp.path();
        run_git(root, &["tag", hand_tag]);
        for args in runs {
            let out = anodizer()
                .current_dir(root)
                .env("NO_COLOR", "1")
                .env("GITHUB_TOKEN", "ghp_test")
                .args(args)
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout).into_owned()
                + &String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(1), "{shape}: {args:?}:\n{text}");
            let errors: Vec<&str> = text
                .lines()
                .filter_map(|l| l.trim_start().strip_prefix("Error "))
                .collect();
            assert_eq!(errors, [expected.as_str()], "{shape}: {args:?}:\n{text}");
            assert!(
                !root.join("dist").join("artifacts.json").exists(),
                "{shape}: no stage ran"
            );
        }

        // The same tag behind HEAD: a dry run goes on, warns with the line
        // and repeats it in its Summary.
        fs::write(root.join("NOTES"), "later\n").unwrap();
        git_add_commit(root, "chore: a commit past the tag");
        let stop = format!("{expected}; a real release would stop here.");
        for args in runs.iter().filter(|a| a.contains(&"--dry-run")) {
            // The changelog asks GitHub for each commit author's login.
            let out = anodizer()
                .github_api_refused()
                .current_dir(root)
                .env("NO_COLOR", "1")
                .env("GITHUB_TOKEN", "ghp_test")
                .args(args)
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout).into_owned()
                + &String::from_utf8_lossy(&out.stderr);
            assert!(
                out.status.success(),
                "{shape}: {args:?} behind HEAD goes on:\n{text}"
            );
            let warnings: Vec<&str> = text
                .lines()
                .filter_map(|l| l.trim_start().strip_prefix("Warning "))
                .filter(|l| *l == stop)
                .collect();
            assert_eq!(
                warnings.len(),
                2,
                "{shape}: {args:?} warns at setup and in the Summary:\n{text}"
            );
        }
    }
}

/// A crate whose `release.github` names only a token takes owner and name
/// from the top-level `release:` block, so the remote naming that repository
/// is the release remote: a fork `origin` beside an `upstream` naming
/// `acme/proj` reads `upstream` with no fallback line, in a single crate,
/// lockstep, per-crate tags and a `workspaces:` group.
#[test]
fn a_token_only_crate_block_names_the_top_level_repository_in_every_config_mode() {
    const FALLBACK: &str = "no remote names the release repository";
    let extra = "release:\n  github: { owner: acme, name: proj }\n";
    for (shape, config, members, released, _) in unpushed_tag_cases(extra) {
        let config: String = config
            .lines()
            .flat_map(|line| {
                let mut out = vec![line.to_string()];
                if line.trim_start().starts_with("tag_template:") {
                    let indent = &line[..line.len() - line.trim_start().len()];
                    out.push(format!("{indent}release:"));
                    out.push(format!("{indent}  github: {{ token: t }}"));
                }
                out
            })
            .map(|l| l + "\n")
            .collect();
        assert!(config.contains("github: { token: t }"), "{shape}: {config}");
        let tmp = version_source_repo(&members, &config, &released, "feat: core thing");
        let root = tmp.path();
        let parent = TempDir::new().unwrap();
        for bare in ["fork.git", "upstream.git"] {
            run_git(
                parent.path(),
                &["init", "-q", "--bare", "-b", "master", bare],
            );
        }
        let fork = parent.path().join("fork.git");
        let upstream = parent.path().join("upstream.git");
        run_git(root, &["remote", "add", "origin", fork.to_str().unwrap()]);
        run_git(
            root,
            &[
                "remote",
                "add",
                "upstream",
                "https://github.com/acme/proj.git",
            ],
        );
        run_git(
            root,
            &[
                "config",
                &format!("url.{}.insteadOf", upstream.display()),
                "https://github.com/acme/proj.git",
            ],
        );
        for remote in ["origin", "upstream"] {
            run_git(root, &["push", "-q", remote, "master", "--tags"]);
        }

        let (ok, out) = run_anodizer(root, &["tag", "--dry-run"]);
        assert!(ok, "{shape}: tag --dry-run:\n{out}");
        assert!(!out.contains(FALLBACK), "{shape}: upstream matched:\n{out}");
        let (ok, out) = run_anodizer(root, &["release", "--dry-run", "--all", "-v"]);
        assert!(ok, "{shape}: release --dry-run --all -v:\n{out}");
        assert!(!out.contains(FALLBACK), "{shape}: upstream matched:\n{out}");
        assert!(
            out.contains("acme/proj"),
            "{shape}: the release names the top-level repository:\n{out}"
        );
        let (_, out) = run_anodizer(root, &["check", "config"]);
        assert!(!out.contains(FALLBACK), "{shape}: check config:\n{out}");
    }
}
