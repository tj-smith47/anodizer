//! A crate's `before` / `after` hook lanes fire where the root lanes fire,
//! and the `after` lanes fire once per release: across the CI flow
//! (`check determinism --preserve-dist`, then `release --publish-only`) and
//! across a `--split` / `--merge` pair. The table is "Where each lane
//! runs" on `docs/site/content/docs/general/hooks.md`.
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

mod common;

use anodizer_core::test_helpers::shell_script::HookShell;
use common::{host_triple, run_git, tool_on_path};
use std::path::Path;

/// A YAML single-quoted scalar of `text`.
fn yaml_quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// A hook that appends `<lane> [<CrateName>] <Version>` to `log`.
fn lane_hook(lane: &str, log: &Path) -> String {
    yaml_quoted(&HookShell::on_this_host().append_line(
        &format!("{lane} [{{{{ CrateName | default(value='-') }}}}] {{{{ Version }}}}"),
        log,
    ))
}

/// A two-crate workspace whose crates tag on their own families, both
/// tagged at HEAD, with the root and crate lanes writing to `log`.
fn per_crate_repo(dir: &Path, log: &Path) {
    std::fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    for name in ["a", "b"] {
        let root = dir.join("crates").join(name);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            format!(
                "[package]\nname = \"lane-{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[[bin]]\nname = \"lane-{name}\"\npath = \"src/main.rs\"\n"
            ),
        )
        .unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    }
    let host = host_triple();
    let mut yaml = format!(
        "before:\n  hooks: [{}]\nafter:\n  hooks: [{}]\ncrates:\n",
        lane_hook("root-before", log),
        lane_hook("root-after", log)
    );
    for name in ["a", "b"] {
        yaml.push_str(&format!(
            "  - name: {name}\n    path: crates/{name}\n    tag_template: \"{name}-v{{{{ Version }}}}\"\n    builds:\n      - id: {name}\n        binary: lane-{name}\n        targets: [\"{host}\"]\n    before:\n      hooks: [{}]\n    after:\n      hooks: [{}]\n",
            lane_hook("crate-before", log),
            lane_hook("crate-after", log)
        ));
    }
    std::fs::write(dir.join(".anodizer.yaml"), yaml).unwrap();
    std::fs::write(dir.join(".gitignore"), "target\ndist\nCargo.lock\n").unwrap();
    run_git(dir, &["init", "-q", "-b", "master"]);
    run_git(dir, &["config", "user.email", "test@test.com"]);
    run_git(dir, &["config", "user.name", "Test"]);
    run_git(dir, &["add", "-A"]);
    run_git(dir, &["commit", "-q", "-m", "init"]);
    for tag in ["a-v0.1.0", "b-v0.1.0"] {
        run_git(dir, &["tag", "-a", tag, "-m", tag]);
    }
}

fn anodizer(dir: &Path, args: &[&str]) {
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
    assert!(
        out.status.success(),
        "anodizer {args:?} failed:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Each line the hooks wrote since `from`, as `<lane> [<crate>]`, the
/// version checked to be present and returned beside it.
fn lane_lines(log: &Path, from: usize) -> Vec<(String, String)> {
    let text = anodizer_core::test_helpers::shell_script::read_output(log).unwrap_or_default();
    text.lines()
        .skip(from)
        .map(|line| {
            let (lane_crate, version) = line
                .rsplit_once(' ')
                .unwrap_or_else(|| panic!("a hook line names its version: {line:?}"));
            assert!(!version.is_empty(), "{line:?}");
            (lane_crate.to_string(), version.to_string())
        })
        .collect()
}

#[test]
fn every_hook_lane_fires_once_per_release_across_the_ci_flow_and_a_split_merge_pair() {
    if !tool_on_path("cargo") || !tool_on_path("git") {
        eprintln!("SKIP: cargo or git missing from PATH");
        return;
    }

    // The CI flow: the determinism harness rebuilds, then a publish run
    // ships what it preserved.
    let tmp = tempfile::TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let log = tmp.path().join("lanes.log");
    per_crate_repo(&repo, &log);
    let host = host_triple();
    let preserved = tmp.path().join("preserved");
    anodizer(
        &repo,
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
    // The publish job downloads the preserved dist into its checkout.
    let _ = std::fs::remove_dir_all(repo.join("dist"));
    std::fs::rename(&preserved, repo.join("dist")).unwrap();
    let rebuilds = lane_lines(&log, 0);
    assert!(
        rebuilds.iter().all(|(lane, _)| lane.contains("-before ")),
        "a rebuild runs only the before lanes: {rebuilds:?}"
    );
    for name in ["a", "b"] {
        assert!(
            rebuilds
                .iter()
                .any(|(l, _)| *l == format!("crate-before [{name}]")),
            "the rebuild runs crate {name}'s before lane: {rebuilds:?}"
        );
    }

    anodizer(
        &repo,
        &[
            "release",
            "--publish-only",
            "--skip=release,announce,verify-release",
        ],
    );
    let publish = lane_lines(&log, rebuilds.len());
    let lanes: Vec<&str> = publish.iter().map(|(l, _)| l.as_str()).collect();
    assert_eq!(
        lanes[..2],
        ["crate-after [a]", "crate-after [b]"],
        "the publish run fires each crate's after lane once, then the root one: {publish:?}"
    );
    assert_eq!(lanes.len(), 3, "{publish:?}");
    assert!(lanes[2].starts_with("root-after "), "{publish:?}");
    assert!(
        publish.iter().all(|(_, v)| v == "0.1.0"),
        "the publish run renders each crate's own tag: {publish:?}"
    );

    // A split shard and its merge.
    let tmp = tempfile::TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let log = tmp.path().join("lanes.log");
    per_crate_repo(&repo, &log);
    anodizer(&repo, &["release", "--snapshot", "--split"]);
    let split = lane_lines(&log, 0);
    anodizer(&repo, &["release", "--snapshot", "--merge"]);
    let merge = lane_lines(&log, split.len());
    let crate_lanes = |lines: &[(String, String)]| -> Vec<String> {
        lines
            .iter()
            .map(|(l, _)| l.clone())
            .filter(|l| l.starts_with("crate-"))
            .collect()
    };
    assert_eq!(
        crate_lanes(&split),
        ["crate-before [a]", "crate-before [b]"],
        "a split shard runs the before lanes and no after lane: {split:?}"
    );
    assert!(split[0].0.starts_with("root-before "), "{split:?}");
    assert_eq!(split.len(), 3, "{split:?}");
    assert_eq!(
        crate_lanes(&merge),
        [
            "crate-before [a]",
            "crate-before [b]",
            "crate-after [a]",
            "crate-after [b]"
        ],
        "the merge runs both lanes, each crate once: {merge:?}"
    );
    assert_eq!(merge.len(), 6, "{merge:?}");
    assert!(merge[0].0.starts_with("root-before "), "{merge:?}");
    assert!(merge[5].0.starts_with("root-after "), "{merge:?}");
}
