//! The skip lines the selection, custom publisher, milestone, announce and
//! release workflow pages quote are what a release prints, in a single
//! crate, a lockstep workspace, crates tagged on their own cadence and
//! `workspaces:` groups, under a dry run, a snapshot and `--publish-only`.
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

use anodizer_core::test_helpers::docs_pages::{fenced_blocks, read_docs_page};

fn git(dir: &Path, args: &[&str]) {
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
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// What a fixture repository configures beside its crates.
#[derive(Clone, Copy, PartialEq)]
enum Fixture {
    /// A release block on every crate, an announce webhook, a milestone
    /// close and a custom publisher.
    Full,
    /// Release blocks only: nothing for `publish` to imply a skip of.
    NoExtras,
    /// No release block either: nothing for `release` to imply a skip of.
    Bare,
}

/// A repository in `mode` (`single`, `lockstep`, `per-crate`, or
/// `workspaces`: two `workspaces:` groups tagged on their own cadence),
/// configured as `fixture` says, each crate tagged at HEAD.
fn repo(mode: &str, fixture: Fixture) -> TempDir {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let crates: &[(&str, &str)] = match mode {
        "single" => &[("app", "v")],
        "lockstep" => &[("core", "v"), ("app", "v")],
        _ => &[("core", "core-v"), ("app", "app-v")],
    };
    let mut yaml = String::from("version: 2\nproject_name: proj\n");
    let indent = if mode == "workspaces" { "      " } else { "  " };
    if mode != "workspaces" {
        yaml.push_str("crates:\n");
    } else {
        yaml.push_str("workspaces:\n");
    }
    for (name, prefix) in crates {
        std::fs::create_dir_all(dir.join(format!("{name}/src"))).unwrap();
        std::fs::write(
            dir.join(format!("{name}/Cargo.toml")),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        )
        .unwrap();
        std::fs::write(dir.join(format!("{name}/src/main.rs")), "fn main() {}\n").unwrap();
        if mode == "workspaces" {
            yaml.push_str(&format!("  - name: w{name}\n    crates:\n"));
        }
        yaml.push_str(&format!(
            "{indent}- name: {name}\n{indent}  path: {name}\n{indent}  tag_template: \"{prefix}{{{{ Version }}}}\"\n"
        ));
        if fixture != Fixture::Bare {
            yaml.push_str(&format!(
                "{indent}  release:\n{indent}    github: {{ owner: o, name: proj }}\n"
            ));
        }
    }
    if fixture == Fixture::Full {
        yaml.push_str(
            "announce:\n  webhook:\n    enabled: true\n    endpoint_url: \"http://127.0.0.1:1/hook\"\n    message_template: \"{{ .Tag }}\"\nmilestones:\n  - close: true\n    repo: { owner: o, name: proj }\npublishers:\n  - name: mirror\n    cmd: \"echo mirror\"\n",
        );
    }
    let members: Vec<String> = crates.iter().map(|(n, _)| format!("\"{n}\"")).collect();
    std::fs::write(
        dir.join("Cargo.toml"),
        format!(
            "[workspace]\nmembers = [{}]\nresolver = \"2\"\n",
            members.join(", ")
        ),
    )
    .unwrap();
    std::fs::write(dir.join(".anodizer.yaml"), yaml).unwrap();
    std::fs::write(dir.join(".gitignore"), "dist/\n").unwrap();
    git(dir, &["init", "-q", "-b", "master"]);
    git(
        dir,
        &["remote", "add", "origin", "https://github.com/o/proj.git"],
    );
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "initial"]);
    let mut tags: Vec<String> = crates.iter().map(|(_, p)| format!("{p}0.1.0")).collect();
    tags.dedup();
    for tag in tags {
        git(dir, &["tag", &tag]);
    }
    tmp
}

/// The status lines `anodizer <args>` prints in `dir`, each without its
/// bullet.
fn run_lines(dir: &Path, args: &[&str]) -> Vec<String> {
    let out = anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
        .git_remotes_refused()
        .github_api_refused()
        .args(args)
        .current_dir(dir)
        .env("NO_COLOR", "1")
        .env("GITHUB_TOKEN", "ghp_x")
        .env_remove("GITHUB_ACTIONS")
        .env_remove("CI")
        .output()
        .unwrap();
    let printed = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{args:?} failed:\n{printed}");
    printed
        .lines()
        .map(|line| {
            let line = line.trim();
            line.strip_prefix("\u{2022} ").unwrap_or(line).to_string()
        })
        .collect()
}

/// The status lines `anodizer release --dry-run <extra>` prints in `dir`.
fn release_lines(dir: &Path, extra: &[&str]) -> Vec<String> {
    let mut args = vec!["release", "--dry-run", "--skip=build,sign,sbom,preflight"];
    args.extend_from_slice(extra);
    run_lines(dir, &args)
}

/// The status lines `anodizer release --snapshot` prints in `dir`:
/// a real snapshot run, which puts `publish` in its skip set.
fn snapshot_lines(dir: &Path) -> Vec<String> {
    let lines = run_lines(
        dir,
        &["release", "--snapshot", "--skip=build,sign,sbom,preflight"],
    );
    std::fs::remove_dir_all(dir.join("dist")).unwrap();
    lines
}

/// The status lines `anodizer release --publish-only --dry-run <extra>`
/// prints in `dir`, over a dist written by `release --prepare`, whose
/// `context.json` comes from the serializer the determinism harness
/// preserves a dist with. Crates tagged on their own cadence (`per-crate`,
/// `workspaces`) are prepared one `--crate` at a time into `dist/<crate>/`,
/// the layout the harness writes under `--crate`.
fn publish_only_lines(dir: &Path, mode: &str, extra: &[&str]) -> Vec<String> {
    let dist = dir.join("dist");
    let prepare = ["release", "--prepare", "--skip=build,sign,sbom,preflight"];
    if matches!(mode, "per-crate" | "workspaces") {
        // Staged beside the repository: a directory inside it would leave
        // the second `--prepare` a dirty checkout.
        let staged = TempDir::new_in(dir.parent().unwrap()).unwrap();
        for name in ["core", "app"] {
            let mut args = prepare.to_vec();
            args.extend(["--crate", name]);
            run_lines(dir, &args);
            std::fs::rename(&dist, staged.path().join(name)).unwrap();
        }
        std::fs::create_dir_all(&dist).unwrap();
        for name in ["core", "app"] {
            std::fs::rename(staged.path().join(name), dist.join(name)).unwrap();
        }
    } else {
        run_lines(dir, &prepare);
    }
    let mut args = vec!["release", "--publish-only", "--dry-run", "--skip=preflight"];
    args.extend_from_slice(extra);
    let lines = run_lines(dir, &args);
    std::fs::remove_dir_all(&dist).unwrap();
    lines
}

const MODES: [&str; 4] = ["single", "lockstep", "per-crate", "workspaces"];

/// The lines of the one ```text block that follows `marker` on `page`.
fn block_after(page: &str, marker: &str) -> Vec<String> {
    let (_, rest) = page.split_once(marker).expect("the page holds the marker");
    let block = fenced_blocks(rest)
        .into_iter()
        .next()
        .expect("a block follows the marker");
    assert_eq!(block.info, "text");
    block.body.lines().map(str::to_string).collect()
}

/// Every inline code span on `page` that starts with `prefix`.
fn inline_quotes(page: &str, prefix: &str) -> Vec<String> {
    page.split('`')
        .skip(1)
        .step_by(2)
        .filter(|span| span.starts_with(prefix))
        .map(str::to_string)
        .collect()
}

fn printed_once(lines: &[String], quoted: &str, case: &str) {
    let count = lines.iter().filter(|l| *l == quoted).count();
    assert_eq!(
        count, 1,
        "{case}: `{quoted}` printed {count} times:\n{lines:#?}"
    );
}

fn printed_never(lines: &[String], quoted: &str, case: &str) {
    assert!(
        !lines.iter().any(|l| l == quoted),
        "{case}: `{quoted}` printed for an entry the config does not have:\n{lines:#?}"
    );
}

fn announces(lines: &[String]) -> bool {
    lines.iter().any(|l| l.starts_with("webhook"))
}

#[test]
fn the_skip_lines_quoted_in_the_docs_are_what_a_release_prints_in_every_config_mode() {
    let selecting = read_docs_page("publish/selecting-publishers.md");
    let implied = block_after(&selecting, "says which entry did it:");
    assert_eq!(implied.len(), 4, "{implied:#?}");
    let announce = read_docs_page("announce/_index.md");
    let nothing = block_after(&announce, "print one line and send nothing:");
    assert_eq!(nothing.len(), 1, "{nothing:#?}");
    let custom = inline_quotes(
        &read_docs_page("publish/custom-publishers.md"),
        "skipped custom publishers",
    );
    assert_eq!(custom.len(), 1, "{custom:#?}");
    let milestone = block_after(
        &read_docs_page("publish/milestones.md"),
        "## When the close runs",
    );
    assert_eq!(milestone.len(), 1, "{milestone:#?}");
    let workflow = read_docs_page("general/release-workflow.md");
    let prepare = inline_quotes(&workflow, "skipped ");
    assert_eq!(prepare.len(), 3, "{prepare:#?}");

    for mode in MODES {
        let repo = repo(mode, Fixture::Full);
        let dir = repo.path();

        let case = format!("{mode} --skip=release");
        let lines = release_lines(dir, &["--skip=release"]);
        printed_once(&lines, &implied[0], &case);
        printed_once(&lines, &nothing[0], &case);
        printed_once(&lines, &prepare[2], &case);
        assert!(
            !announces(&lines),
            "{case}: nothing is announced:\n{lines:#?}"
        );

        let case = format!("{mode} --skip=publish");
        let lines = release_lines(dir, &["--skip=publish"]);
        for quoted in &implied[1..] {
            printed_once(&lines, quoted, &case);
        }
        printed_once(&lines, &custom[0], &case);
        printed_once(&lines, &milestone[0], &case);

        let case = format!("{mode} --prepare");
        let lines = release_lines(dir, &["--prepare"]);
        for quoted in &prepare[..2] {
            printed_once(&lines, quoted, &case);
        }

        let case = format!("{mode} --snapshot");
        let lines = snapshot_lines(dir);
        printed_once(&lines, &custom[0], &case);
        printed_once(&lines, &milestone[0], &case);
        assert!(
            !announces(&lines),
            "{case}: nothing is announced:\n{lines:#?}"
        );

        let case = format!("{mode} --publish-only --skip=publish");
        let lines = publish_only_lines(dir, mode, &["--skip=publish"]);
        for quoted in &implied[1..] {
            printed_once(&lines, quoted, &case);
        }

        let case = format!("{mode} --publish-only --skip=release");
        let lines = publish_only_lines(dir, mode, &["--skip=release"]);
        printed_once(&lines, &implied[0], &case);
        printed_once(&lines, &nothing[0], &case);
        assert!(
            !announces(&lines),
            "{case}: nothing is announced:\n{lines:#?}"
        );

        let case = format!("{mode} --publish-only");
        let lines = publish_only_lines(dir, mode, &[]);
        assert!(
            announces(&lines),
            "{case}: a released run announces:\n{lines:#?}"
        );

        let case = format!("{mode} no skip");
        let lines = release_lines(dir, &[]);
        assert!(
            announces(&lines),
            "{case}: a released run announces:\n{lines:#?}"
        );
    }
}

/// A skip implied for an entry the config does not have prints nothing:
/// `--skip=publish`, `--prepare` and `--snapshot` say nothing about an
/// announce, a custom publisher or a milestone close that is not
/// configured, and `--skip=release` nothing about a GitHub release when no
/// crate has a `release:` block.
#[test]
fn an_implied_skip_of_an_entry_the_config_does_not_have_prints_nothing_in_every_config_mode() {
    let implied = block_after(
        &read_docs_page("publish/selecting-publishers.md"),
        "says which entry did it:",
    );
    assert_eq!(implied.len(), 4, "{implied:#?}");
    for mode in MODES {
        let no_extras = repo(mode, Fixture::NoExtras);
        let dir = no_extras.path();
        for (case, lines) in [
            ("--skip=publish", release_lines(dir, &["--skip=publish"])),
            ("--prepare", release_lines(dir, &["--prepare"])),
            ("--snapshot", snapshot_lines(dir)),
            (
                "--publish-only --skip=publish",
                publish_only_lines(dir, mode, &["--skip=publish"]),
            ),
        ] {
            for quoted in &implied[1..] {
                printed_never(&lines, quoted, &format!("{mode} {case}"));
            }
        }
        let lines = release_lines(dir, &["--skip=release"]);
        printed_once(&lines, &implied[0], &format!("{mode} --skip=release"));

        let bare = repo(mode, Fixture::Bare);
        let lines = release_lines(bare.path(), &["--skip=release"]);
        printed_never(&lines, &implied[0], &format!("{mode} bare --skip=release"));
    }
}

/// A workspace's `skip: [publish]` implies announce as `--skip=publish`
/// does, under the same silence: with no `announce:` block nothing is
/// printed about announce for the skip, and with one the line names the
/// workspace once. (A crate the run publishes still reads `skipped announce
/// — no announce config` when there is no block, as every run does.)
/// Read for a `--workspace` dry run and for `--publish-only` over the
/// per-crate dist, where each crate's pass applies its workspace's list.
#[test]
fn a_workspace_skip_of_publish_says_nothing_about_an_announce_the_config_does_not_have() {
    for fixture in [Fixture::NoExtras, Fixture::Full] {
        let repo = repo("workspaces", fixture);
        let dir = repo.path();
        let config = dir.join(".anodizer.yaml");
        let yaml = std::fs::read_to_string(&config).unwrap().replace(
            "  - name: wcore\n    crates:\n",
            "  - name: wcore\n    skip: [publish]\n    crates:\n",
        );
        assert!(yaml.contains("skip: [publish]"), "{yaml}");
        std::fs::write(&config, yaml).unwrap();
        git(dir, &["commit", "-q", "-am", "skip publish in wcore"]);
        for tag in ["core-v0.1.0", "app-v0.1.0"] {
            git(dir, &["tag", "-f", tag]);
        }
        let expected: Vec<&str> = if fixture == Fixture::Full {
            vec!["skipped announce — workspace 'wcore' skips publish"]
        } else {
            vec![]
        };
        for (case, lines) in [
            (
                "--workspace wcore",
                release_lines(dir, &["--workspace", "wcore"]),
            ),
            ("--publish-only", publish_only_lines(dir, "workspaces", &[])),
        ] {
            let announce: Vec<&String> = lines
                .iter()
                .filter(|l| {
                    l.starts_with("skipped announce")
                        && (l.contains(" skips ") || l.contains("implied by"))
                })
                .collect();
            assert_eq!(
                announce,
                expected,
                "{case}, announce configured: {}:\n{lines:#?}",
                fixture == Fixture::Full
            );
        }
    }
}

/// The announce and release workflow pages state where a release split
/// across two CI jobs announces, and a leg that deselects github-release
/// announces nothing.
#[test]
fn the_split_leg_announce_sentence_on_both_pages_is_what_a_leg_does() {
    const SENTENCE: &str = "Announce runs from the leg that runs github-release; a leg that \
         deselects github-release announces nothing and verify-release still verifies the \
         release the other leg made.";
    for page in ["announce/_index.md", "general/release-workflow.md"] {
        let text = read_docs_page(page).replace('\n', " ");
        assert_eq!(text.matches(SENTENCE).count(), 1, "{page} states it once");
    }
    for mode in MODES {
        let repo = repo(mode, Fixture::Full);
        let lines = release_lines(repo.path(), &["--publishers=cargo"]);
        assert!(
            !announces(&lines),
            "{mode} --publishers=cargo: a leg without github-release announces nothing:\n{lines:#?}"
        );
    }
}
