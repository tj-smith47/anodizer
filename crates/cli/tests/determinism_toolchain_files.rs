//! The toolchain the determinism harness's rebuilds compile with: a
//! `rust-toolchain` file git does not track is copied into each rebuild's
//! worktree, and a `RUSTUP_TOOLCHAIN` set where the harness starts is
//! forwarded to every rebuild and named at verbose level. The rows are on
//! `docs/site/content/docs/advanced/determinism.md`.
//!
//! Unix only: the hook that reports the rebuild's toolchain is a `sh`
//! script. The copy itself is plain git and file code, held on every host by
//! the unit tests of `core/src/git/worktree.rs` and the harness.
#![cfg(unix)]
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

#[macro_use]
mod common;

use common::{case_label, host_triple, run_git, tool_on_path};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Single,
    Lockstep,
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

    /// The directories, relative to the repository, that hold a toolchain
    /// file git ignores: the root, a crate directory, or both.
    fn toolchain_dirs(self) -> &'static [&'static str] {
        match self {
            Mode::Single => &["."],
            Mode::Lockstep => &[".", "crates/a"],
            Mode::PerCrate => &["crates/a", "crates/b"],
        }
    }
}

fn package(dir: &Path, name: &str, version: &str) {
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("Cargo.toml"),
        format!(
            "[package]\nname = \"tc-{name}\"\nversion = {version}\nedition = \"2021\"\n\n[[bin]]\nname = \"tc-{name}\"\npath = \"src/main.rs\"\n"
        ),
    )
    .unwrap();
    std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
}

/// A repository laid out as `mode`, tagged at HEAD, with an ignored
/// `rust-toolchain.toml` naming `toolchain` in each of the mode's toolchain
/// directories. Its root `before` hook appends `forwarded <RUSTUP_TOOLCHAIN>`
/// to `log` and fails when the rebuild inherits the variable; otherwise it
/// appends what `rustup show active-toolchain` answers in each of those
/// directories.
fn repo(mode: Mode, dir: &Path, log: &Path, toolchain: &str) {
    std::fs::create_dir_all(dir).unwrap();
    match mode {
        Mode::Single => {
            package(dir, "a", "\"0.1.0\"");
            let manifest = std::fs::read_to_string(dir.join("Cargo.toml")).unwrap();
            std::fs::write(dir.join("Cargo.toml"), format!("{manifest}\n[workspace]\n")).unwrap();
        }
        Mode::Lockstep | Mode::PerCrate => {
            let mut workspace =
                "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\nresolver = \"2\"\n"
                    .to_string();
            let version = if mode == Mode::Lockstep {
                workspace.push_str("[workspace.package]\nversion = \"0.1.0\"\n");
                "{ workspace = true }"
            } else {
                "\"0.1.0\""
            };
            std::fs::write(dir.join("Cargo.toml"), workspace).unwrap();
            for name in mode.crates() {
                package(&dir.join("crates").join(name), name, version);
            }
        }
    }
    let script = format!(
        "if [ -n \"$RUSTUP_TOOLCHAIN\" ]; then echo \"forwarded $RUSTUP_TOOLCHAIN\" >> '{log}'; exit 1; fi; for d in {dirs}; do (cd \"$d\" && rustup show active-toolchain) >> '{log}'; done",
        log = log.display(),
        dirs = mode.toolchain_dirs().join(" "),
    );
    let host = host_triple();
    let mut yaml = format!(
        "project_name: tc\nbefore:\n  hooks: ['{}']\ncrates:\n",
        script.replace('\'', "''")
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
        yaml.push_str(&format!(
            "  - name: {name}\n    path: {path}\n    tag_template: \"{tag_template}\"\n    builds:\n      - id: {name}\n        binary: tc-{name}\n        targets: [\"{host}\"]\n"
        ));
    }
    std::fs::write(dir.join(".anodizer.yaml"), yaml).unwrap();
    std::fs::write(
        dir.join(".gitignore"),
        "target\ndist\nCargo.lock\nrust-toolchain.toml\n",
    )
    .unwrap();
    for rel in mode.toolchain_dirs() {
        std::fs::write(
            dir.join(rel).join("rust-toolchain.toml"),
            format!("[toolchain]\nchannel = \"{toolchain}\"\n"),
        )
        .unwrap();
    }
    run_git(dir, &["init", "-q", "-b", "master"]);
    run_git(dir, &["config", "user.email", "test@test.com"]);
    run_git(dir, &["config", "user.name", "Test"]);
    run_git(dir, &["add", "-A"]);
    run_git(dir, &["commit", "-q", "-m", "init"]);
    let tags: Vec<String> = match mode {
        Mode::PerCrate => mode
            .crates()
            .iter()
            .map(|n| format!("{n}-v0.1.0"))
            .collect(),
        Mode::Single | Mode::Lockstep => vec!["v0.1.0".to_string()],
    };
    for tag in tags {
        run_git(dir, &["tag", "-a", &tag, "-m", &tag]);
    }
}

/// `anodizer -v check determinism` in `dir` with `toolchain_env` as the
/// launching environment's `RUSTUP_TOOLCHAIN` (removed when `None`).
fn harness(dir: &Path, toolchain_env: Option<(&str, &str)>) -> (bool, String) {
    let host = host_triple();
    let mut cmd =
        anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
            .github_api_refused();
    cmd.args([
        "-v",
        "check",
        "determinism",
        "--runs",
        "2",
        "--stages",
        "build",
        "--targets",
        &host,
    ])
    .current_dir(dir)
    .env("NO_COLOR", "1")
    .env_remove("RUSTUP_TOOLCHAIN")
    .env_remove("RUSTUP_TOOLCHAIN_SOURCE");
    if let Some((toolchain, source)) = toolchain_env {
        cmd.env("RUSTUP_TOOLCHAIN", toolchain)
            .env("RUSTUP_TOOLCHAIN_SOURCE", source);
    }
    let out = cmd.output().expect("invoke anodizer");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

/// The toolchain rustup gives this test (cargo's proxy sets
/// `RUSTUP_TOOLCHAIN` for every process it starts), or `None` off rustup.
fn host_toolchain() -> Option<String> {
    let ci = std::env::var("CI").is_ok_and(|v| !v.is_empty() && v != "false" && v != "0");
    let toolchain = std::env::var("RUSTUP_TOOLCHAIN")
        .ok()
        .filter(|t| !t.is_empty());
    let ready = tool_on_path("cargo") && tool_on_path("git") && tool_on_path("rustup");
    match (ready, toolchain) {
        (true, Some(toolchain)) => Some(toolchain),
        _ => {
            assert!(
                !ci,
                "cargo, git and rustup on PATH and a RUSTUP_TOOLCHAIN from rustup's cargo are required under CI"
            );
            eprintln!("SKIP: cargo, git or rustup missing, or cargo not started by rustup");
            None
        }
    }
}

/// With no `RUSTUP_TOOLCHAIN` where the harness starts, each rebuild finds
/// the ignored `rust-toolchain.toml` files at the same place in its own
/// worktree: rustup in the rebuild reads its toolchain from the worktree's
/// copy, and the run names each copy and the unset variable.
/// The default-level line naming the copy of `rel`'s toolchain file when no
/// `RUSTUP_TOOLCHAIN` is forwarded.
fn copy_line(rel: &str) -> String {
    let shown = Path::new(rel).join("rust-toolchain.toml");
    let shown = shown.to_string_lossy();
    let shown = shown.strip_prefix("./").unwrap_or(&shown);
    format!(
        "copied {shown} into the rebuild worktree: git does not track it, and it selects the toolchain"
    )
}

fn an_ignored_toolchain_file_reaches_every_rebuild_in_every_config_mode(mode: Mode) {
    let page = anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/determinism.md");
    let quoted: Vec<&str> = page
        .lines()
        .filter(|l| {
            l.starts_with("copied ")
                && l.contains("into the rebuild worktree")
                && !l.contains("RUSTUP_TOOLCHAIN=")
        })
        .collect();
    let Some(toolchain) = host_toolchain() else {
        return;
    };
    let mut printed = Vec::new();
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().join("repo");
    let log = tmp.path().join("active.log");
    repo(mode, &dir, &log, &toolchain);

    let (ok, out) = harness(&dir, None);
    printed.extend(
        out.lines()
            .filter_map(|l| l.find("copied ").map(|i| l[i..].to_string())),
    );
    assert!(ok, "{mode:?}: the harness failed:\n{out}");

    for rel in mode.toolchain_dirs() {
        let line = copy_line(rel);
        assert_eq!(out.matches(&line).count(), 1, "{mode:?}: {line}\n{out}");
    }
    assert!(
        out.contains(
            "rebuild toolchain: RUSTUP_TOOLCHAIN is not set, so rustup picks each build's \
                 toolchain from the rust-toolchain files in the worktree, else its default"
        ),
        "{mode:?}:\n{out}"
    );

    let active = std::fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = active.lines().collect();
    // Two rebuilds, one answer per toolchain directory each.
    assert_eq!(
        lines.len(),
        2 * mode.toolchain_dirs().len(),
        "{mode:?}:\n{active}"
    );
    for (i, line) in lines.iter().enumerate() {
        let rel = mode.toolchain_dirs()[i % mode.toolchain_dirs().len()];
        let file = if rel == "." {
            "/rust-toolchain.toml'".to_string()
        } else {
            format!("/{rel}/rust-toolchain.toml'")
        };
        assert!(
            line.starts_with(&toolchain)
                && line.contains("anodizer-determinism-")
                && line.contains(&file),
            "{mode:?}: the rebuild must read {rel}'s toolchain from the worktree's copy: {line}\n{active}"
        );
    }
    assert_eq!(quoted.len(), 1, "the determinism page quotes one copy line");
    let prints = |m: Mode, line: &str| m.toolchain_dirs().iter().any(|r| copy_line(r) == line);
    for line in quoted {
        assert!(
            MODES.iter().any(|&m| prints(m, line)),
            "the page's line is one a config mode prints: {line}"
        );
        if prints(mode, line) {
            assert!(
                printed.iter().any(|p| p == line),
                "{mode:?}: the page's line is what a run prints: {line}\n{printed:#?}"
            );
        }
    }
}

/// Each config mode under its case label.
fn modes() -> Vec<(String, Mode)> {
    MODES.iter().map(|&m| (case_label(&[&m]), m)).collect()
}

case_tests!(an_ignored_toolchain_file_reaches_every_rebuild_in_every_config_mode:
    modes => an_ignored_toolchain_file_reaches_every_rebuild_in_every_config_mode
    { single, lockstep, per_crate });

/// A `RUSTUP_TOOLCHAIN` set where the harness starts reaches the rebuild,
/// and the verbose line names it and where rustup took it from. The hook
/// fails once it has seen the variable, so no compile runs.
fn a_launching_toolchain_is_forwarded_and_named_in_every_config_mode(mode: Mode) {
    let Some(toolchain) = host_toolchain() else {
        return;
    };
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path().join("repo");
    let log = tmp.path().join("active.log");
    repo(mode, &dir, &log, &toolchain);

    let (ok, out) = harness(&dir, Some((&toolchain, "env")));
    assert!(
        !ok,
        "{mode:?}: the hook fails on a forwarded toolchain:\n{out}"
    );
    let line = format!(
        "rebuild toolchain: RUSTUP_TOOLCHAIN={toolchain} (set in the environment), \
             forwarded to every rebuild; it overrides every rust-toolchain file in the \
             worktree, as it does for a release started the same way"
    );
    assert!(out.contains(&line), "{mode:?}:\n{out}");
    let page = anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/determinism.md");
    // The copy line says the forwarded toolchain overrides the file,
    // never that the file selects the toolchain.
    assert!(
        !out.contains("and it selects the toolchain"),
        "{mode:?}: a forwarded toolchain overrides the copied file:\n{out}"
    );
    for rel in mode.toolchain_dirs() {
        let shown = Path::new(rel).join("rust-toolchain.toml");
        let shown = shown.to_string_lossy();
        let shown = shown.strip_prefix("./").unwrap_or(&shown);
        let copy = format!(
            "copied {shown} into the rebuild worktree: git does not track it; \
                 RUSTUP_TOOLCHAIN={toolchain} is forwarded to every rebuild and overrides it"
        );
        assert_eq!(out.matches(&copy).count(), 1, "{mode:?}: {copy}\n{out}");
        if mode == Mode::Lockstep && *rel == "crates/a" {
            let documented = copy.replace(&format!("={toolchain} "), "=1.100.0 ");
            assert_eq!(
                page.lines().filter(|l| *l == documented).count(),
                1,
                "the determinism page quotes the forwarded copy line once: {documented}"
            );
        }
    }
    // The page quotes the line with the toolchain written as 1.100.0.
    let documented = line.replace(&format!("={toolchain} "), "=1.100.0 ");
    assert_eq!(
        page.matches(&format!("`{documented}`")).count(),
        1,
        "the determinism page quotes the verbose line once: {documented}"
    );
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        format!("forwarded {toolchain}\n"),
        "{mode:?}"
    );
}

case_tests!(a_launching_toolchain_is_forwarded_and_named_in_every_config_mode:
    modes => a_launching_toolchain_is_forwarded_and_named_in_every_config_mode
    { single, lockstep, per_crate });
