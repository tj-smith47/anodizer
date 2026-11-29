//! A tag run that cuts nothing prints one `skipped tag — <reason>` line on
//! stderr at the default level and keeps its stdout payload, in a single
//! crate, a lockstep workspace, crates tagged on their own cadence (the
//! per-crate loop and `tag --crate`) and `workspaces:` groups, with and
//! without `--dry-run`.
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

/// A fixed author, committer and date, so a commit's hash is the same on
/// every run and the page can quote it.
fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z");
            cmd
        },
        "git",
    );
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn git(dir: &Path, args: &[&str]) {
    git_out(dir, args);
}

const MODES: [&str; 5] = ["single", "lockstep", "per-crate", "workspaces", "no-crates"];

fn crates_of(mode: &str) -> &'static [(&'static str, &'static str)] {
    match mode {
        "single" => &[("app", "v")],
        "lockstep" => &[("core", "v"), ("app", "v")],
        "no-crates" => &[],
        _ => &[("core", "core-v"), ("app", "app-v")],
    }
}

/// A repository in `mode`, each crate tagged at its first commit and pushed
/// to a local bare `origin`, with `tag_section` appended to the config. The
/// bare remote sits beside the checkout in the returned directory.
fn repo(mode: &str, tag_section: &str) -> TempDir {
    let tmp = TempDir::new().unwrap();
    let origin = tmp.path().join("origin.git");
    let dir = tmp.path().join("repo");
    std::fs::create_dir_all(&dir).unwrap();
    git(
        tmp.path(),
        &["init", "-q", "--bare", "--object-format=sha1", "origin.git"],
    );
    let crates = crates_of(mode);
    let lockstep = mode == "lockstep";
    let mut yaml = String::from("version: 2\nproject_name: proj\n");
    let indent = if mode == "workspaces" { "      " } else { "  " };
    yaml.push_str(match mode {
        "workspaces" => "workspaces:\n",
        "no-crates" => "",
        _ => "crates:\n",
    });
    for (name, prefix) in crates {
        std::fs::create_dir_all(dir.join(format!("{name}/src"))).unwrap();
        let version = if lockstep {
            "version.workspace = true"
        } else {
            "version = \"0.1.0\""
        };
        std::fs::write(
            dir.join(format!("{name}/Cargo.toml")),
            format!("[package]\nname = \"{name}\"\n{version}\nedition = \"2021\"\n"),
        )
        .unwrap();
        std::fs::write(dir.join(format!("{name}/src/main.rs")), "fn main() {}\n").unwrap();
        if mode == "workspaces" {
            yaml.push_str(&format!("  - name: w{name}\n    crates:\n"));
        }
        yaml.push_str(&format!(
            "{indent}- name: {name}\n{indent}  path: {name}\n{indent}  tag_template: \"{prefix}{{{{ Version }}}}\"\n"
        ));
    }
    yaml.push_str(tag_section);
    let members: Vec<String> = crates.iter().map(|(n, _)| format!("\"{n}\"")).collect();
    let package = if lockstep {
        "\n[workspace.package]\nversion = \"0.1.0\"\n"
    } else {
        ""
    };
    let manifest = if mode == "no-crates" {
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        "[package]\nname = \"proj\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n"
            .to_string()
    } else {
        format!(
            "[workspace]\nmembers = [{}]\nresolver = \"2\"\n{package}",
            members.join(", ")
        )
    };
    std::fs::write(dir.join("Cargo.toml"), manifest).unwrap();
    std::fs::write(dir.join(".anodizer.yaml"), yaml).unwrap();
    // sha1 and a fixed abbreviation keep the quoted short hash its length.
    git(
        &dir,
        &["init", "-q", "-b", "master", "--object-format=sha1"],
    );
    git(&dir, &["config", "core.abbrev", "7"]);
    git(&dir, &["remote", "add", "origin", origin.to_str().unwrap()]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["commit", "-q", "-m", "initial"]);
    let mut tags: Vec<String> = crates.iter().map(|(_, p)| format!("{p}0.1.0")).collect();
    if crates.is_empty() {
        tags.push("v0.1.0".to_string());
    }
    tags.dedup();
    for tag in &tags {
        git(&dir, &["tag", tag]);
    }
    git(&dir, &["push", "-q", "origin", "master", "--tags"]);
    tmp
}

fn checkout(tmp: &TempDir) -> std::path::PathBuf {
    tmp.path().join("repo")
}

/// A commit touching every crate, so each crate's window holds it; with no
/// `crates:` block, the root package.
fn commit(dir: &Path, mode: &str, subject: &str) {
    let mut dirs: Vec<&str> = crates_of(mode).iter().map(|(name, _)| *name).collect();
    if dirs.is_empty() {
        dirs.push(".");
    }
    for name in dirs {
        let file = dir.join(format!("{name}/src/main.rs"));
        let mut text = std::fs::read_to_string(&file).unwrap();
        text.push_str(&format!("// {subject}\n"));
        std::fs::write(&file, text).unwrap();
    }
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", subject]);
}

/// The cfgd shape: three `fix:` commits, then a `ci:` commit carrying the
/// none token. Returns the short hash of that commit.
fn cfgd_shape(dir: &Path, mode: &str) -> String {
    for subject in ["fix: a", "fix: b", "fix: c"] {
        commit(dir, mode, subject);
    }
    commit(dir, mode, "ci: pin the runner image #none");
    git_out(dir, &["rev-parse", "--short", "HEAD"])
}

struct Run {
    stdout: String,
    /// The stderr lines starting `skipped tag`, each without its bullet.
    skip_lines: Vec<String>,
    stderr: String,
}

fn tag(dir: &Path, args: &[&str]) -> Run {
    let out = anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
        .arg("tag")
        .args(args)
        .current_dir(dir)
        .env("NO_COLOR", "1")
        .env_remove("GITHUB_ACTIONS")
        .env_remove("CI")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        out.status.success(),
        "tag {args:?} failed:\n{stdout}\n{stderr}"
    );
    let skip_lines = stderr
        .lines()
        .map(|l| {
            let l = l.trim();
            l.strip_prefix("\u{2022} ").unwrap_or(l).to_string()
        })
        .filter(|l| l.starts_with("skipped tag"))
        .collect();
    Run {
        stdout,
        skip_lines,
        stderr,
    }
}

/// How a mode is driven: the arguments of the run, and whether the run takes
/// the per-crate loop.
fn shapes(mode: &str) -> Vec<(Vec<&'static str>, bool)> {
    match mode {
        "single" | "lockstep" | "no-crates" => vec![(vec![], false)],
        _ => vec![(vec![], true), (vec!["--crate", "core"], false)],
    }
}

const NOTHING_TAGGED: &str = "anodizer-output crates=[]\nanodizer-output versions={}\n";

fn unchanged_stdout(prev: &str) -> String {
    format!("new_tag={prev}\nold_tag={prev}\npart=none\n")
}

fn crate_line(name: &str, reason: &str) -> String {
    format!("skipped tag for crate '{name}' — {reason}")
}

fn veto_reason(sha: &str, since: &str, flag: &str) -> String {
    format!(
        "{sha} \"ci: pin the runner image #none\" carries #none, which holds back the patch \
         release 3 commits since {since} ask for (\"fix: c\", \"fix: b\" and \"fix: a\"); to \
         release, push a commit carrying #patch, #minor or #major, or pass {flag}"
    )
}

/// The previous tag of the crate a single run reads: the repository's `v`
/// family, or `core`'s own under `--crate core`.
fn single_prev(mode: &str) -> &'static str {
    match mode {
        "single" | "lockstep" | "no-crates" => "v0.1.0",
        _ => "core-v0.1.0",
    }
}

#[test]
fn the_cfgd_shape_names_the_vetoing_commit_and_the_held_back_patch_in_every_config_mode() {
    for mode in MODES {
        let tmp = repo(mode, "");
        let dir = checkout(&tmp);
        let sha = cfgd_shape(&dir, mode);
        for (args, per_crate) in shapes(mode) {
            for dry in [false, true] {
                let mut all = args.clone();
                if dry {
                    all.push("--dry-run");
                }
                let run = tag(&dir, &all);
                let case = format!("{mode} {all:?}");
                if per_crate {
                    assert_eq!(run.stdout, NOTHING_TAGGED, "{case}");
                    let expected: Vec<String> = crates_of(mode)
                        .iter()
                        .map(|(name, prefix)| {
                            crate_line(
                                name,
                                &veto_reason(
                                    &sha,
                                    &format!("{prefix}0.1.0"),
                                    &format!("--crate {name} --version"),
                                ),
                            )
                        })
                        .collect();
                    assert_eq!(run.skip_lines, expected, "{case}\n{}", run.stderr);
                } else {
                    let prev = single_prev(mode);
                    assert_eq!(run.stdout, unchanged_stdout(prev), "{case}");
                    assert_eq!(
                        run.skip_lines,
                        vec![format!(
                            "skipped tag — {}",
                            veto_reason(&sha, prev, "--version")
                        )],
                        "{case}\n{}",
                        run.stderr
                    );
                }
            }
            // The remedy the line names cuts the version it is given.
            let mut remedy = args.clone();
            remedy.extend(["--version", "0.2.0", "--dry-run"]);
            if per_crate {
                remedy.splice(0..0, ["--crate", "core"]);
            }
            let run = tag(&dir, &remedy);
            assert!(
                run.stdout.contains("0.2.0") && !run.stdout.contains("part=none\n\n"),
                "{mode} {remedy:?}: {}",
                run.stdout
            );
            assert!(run.skip_lines.is_empty(), "{mode} {remedy:?}");
            // `--quiet` hides the line and keeps the payload.
            let mut quiet = args.clone();
            quiet.extend(["--quiet", "--dry-run"]);
            let run = tag(&dir, &quiet);
            assert!(
                run.skip_lines.is_empty(),
                "{mode} {quiet:?}: {}",
                run.stderr
            );
            if per_crate {
                assert_eq!(run.stdout, NOTHING_TAGGED);
            } else {
                assert_eq!(run.stdout, unchanged_stdout(single_prev(mode)));
            }
        }
        // A later commit carrying the patch token outranks the veto.
        commit(&dir, mode, "chore: release it #patch");
        for (args, _) in shapes(mode) {
            let mut all = args.clone();
            all.push("--dry-run");
            let run = tag(&dir, &all);
            assert!(run.skip_lines.is_empty(), "{mode} {all:?}: {}", run.stderr);
            assert!(
                run.stdout.contains("0.1.1"),
                "{mode} {all:?}: {}",
                run.stdout
            );
        }
    }
}

#[test]
fn a_window_with_no_release_worthy_commit_says_so_in_every_config_mode() {
    for mode in MODES {
        let tmp = repo(mode, "");
        let dir = checkout(&tmp);
        commit(&dir, mode, "chore: tidy");
        for (args, per_crate) in shapes(mode) {
            for dry in [false, true] {
                let mut all = args.clone();
                if dry {
                    all.push("--dry-run");
                }
                let run = tag(&dir, &all);
                let reason = |since: &str| {
                    format!(
                        "no release-worthy commit among 1 commit since {since}, default_bump is \
                         none, and Cargo.toml is not ahead of {since}"
                    )
                };
                if per_crate {
                    assert_eq!(run.stdout, NOTHING_TAGGED);
                    let expected: Vec<String> = crates_of(mode)
                        .iter()
                        .map(|(name, prefix)| crate_line(name, &reason(&format!("{prefix}0.1.0"))))
                        .collect();
                    assert_eq!(run.skip_lines, expected, "{mode} {all:?}");
                } else {
                    let prev = single_prev(mode);
                    assert_eq!(run.stdout, unchanged_stdout(prev));
                    assert_eq!(
                        run.skip_lines,
                        vec![format!("skipped tag — {}", reason(prev))],
                        "{mode} {all:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn a_tagged_head_says_nothing_changed_in_every_config_mode() {
    for mode in MODES {
        let tmp = repo(mode, "");
        let dir = checkout(&tmp);
        for (args, per_crate) in shapes(mode) {
            for dry in [false, true] {
                let mut all = args.clone();
                if dry {
                    all.push("--dry-run");
                }
                let run = tag(&dir, &all);
                if per_crate {
                    assert_eq!(run.stdout, NOTHING_TAGGED);
                    let expected: Vec<String> = crates_of(mode)
                        .iter()
                        .map(|(name, prefix)| {
                            crate_line(name, &format!("no changes since {prefix}0.1.0"))
                        })
                        .collect();
                    assert_eq!(run.skip_lines, expected, "{mode} {all:?}");
                } else {
                    let prev = single_prev(mode);
                    assert_eq!(run.stdout, unchanged_stdout(prev));
                    assert_eq!(
                        run.skip_lines,
                        vec![format!("skipped tag — no changes since {prev}")],
                        "{mode} {all:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn a_branch_outside_release_branches_is_named_in_every_config_mode() {
    let line = "skipped tag — branch 'master' is not a release branch (release_branches: main)";
    for mode in MODES {
        let tmp = repo(mode, "tag:\n  release_branches:\n    - main\n");
        let dir = checkout(&tmp);
        commit(&dir, mode, "fix: a");
        for (args, per_crate) in shapes(mode) {
            for dry in [false, true] {
                let mut all = args.clone();
                if dry {
                    all.push("--dry-run");
                }
                let run = tag(&dir, &all);
                assert_eq!(run.skip_lines, vec![line.to_string()], "{mode} {all:?}");
                if per_crate {
                    assert_eq!(run.stdout, NOTHING_TAGGED);
                } else {
                    let prev = single_prev(mode);
                    assert!(
                        run.stdout
                            .ends_with(&format!("\nold_tag={prev}\npart=none\n")),
                        "{mode} {all:?}: {}",
                        run.stdout
                    );
                }
            }
        }
    }
}

/// In a depth-1 clone the release tags' commits are not fetched. The skip
/// for a branch outside `release_branches` reads no commit window, so it
/// takes the remote's newest tag by name, exits 0 with its line and writes
/// no ref.
#[test]
fn a_branch_outside_release_branches_skips_in_a_shallow_clone_in_every_config_mode() {
    let line = "skipped tag — branch 'master' is not a release branch (release_branches: main)";
    for mode in MODES {
        let tmp = repo(mode, "tag:\n  release_branches:\n    - main\n");
        let dir = checkout(&tmp);
        commit(&dir, mode, "fix: a");
        commit(&dir, mode, "fix: b");
        git(&dir, &["push", "-q", "origin", "master"]);
        // A local path ignores --depth; git shallows only a file:// URL.
        let path = tmp
            .path()
            .join("origin.git")
            .display()
            .to_string()
            .replace('\\', "/");
        let origin = if path.starts_with('/') {
            format!("file://{path}")
        } else {
            format!("file:///{path}")
        };
        git(
            tmp.path(),
            &["clone", "-q", "--depth", "1", &origin, "shallow"],
        );
        let shallow = tmp.path().join("shallow");
        let refs_before = git_out(&shallow, &["for-each-ref"]);
        for (args, per_crate) in shapes(mode) {
            for dry in [false, true] {
                let mut all = args.clone();
                if dry {
                    all.push("--dry-run");
                }
                let run = tag(&shallow, &all);
                assert_eq!(
                    run.skip_lines,
                    vec![line.to_string()],
                    "{mode} {all:?}\n{}",
                    run.stderr
                );
                if per_crate {
                    assert_eq!(run.stdout, NOTHING_TAGGED);
                } else {
                    let prev = single_prev(mode);
                    assert!(
                        run.stdout
                            .ends_with(&format!("\nold_tag={prev}\npart=none\n")),
                        "{mode} {all:?}: {}",
                        run.stdout
                    );
                }
            }
        }
        assert_eq!(
            git_out(&shallow, &["for-each-ref"]),
            refs_before,
            "{mode}: the skip wrote a ref"
        );
    }
}

#[test]
fn the_skip_lines_quoted_on_the_auto_tagging_page_are_what_tag_prints() {
    let page = read_docs_page("advanced/auto-tagging.md");
    let (_, rest) = page
        .split_once("### When nothing is cut")
        .expect("the page has the section");
    let block = fenced_blocks(rest)
        .into_iter()
        .next()
        .expect("a block follows the heading");
    assert_eq!(block.info, "text");
    let quoted: Vec<String> = block.body.lines().map(str::to_string).collect();
    assert_eq!(quoted.len(), 4, "{quoted:#?}");

    let mut produced: Vec<String> = Vec::new();
    let tmp = repo("single", "");
    let dir = checkout(&tmp);
    cfgd_shape(&dir, "single");
    produced.extend(tag(&dir, &[]).skip_lines);
    let tmp = repo("single", "");
    let dir = checkout(&tmp);
    commit(&dir, "single", "chore: tidy");
    produced.extend(tag(&dir, &[]).skip_lines);
    let tmp = repo("single", "");
    produced.extend(tag(&checkout(&tmp), &[]).skip_lines);
    let tmp = repo("single", "tag:\n  release_branches:\n    - main\n");
    let dir = checkout(&tmp);
    commit(&dir, "single", "fix: a");
    produced.extend(tag(&dir, &[]).skip_lines);
    assert_eq!(produced, quoted);

    // The inline quotes beside the block.
    for spelling in [
        "`… carries #none, and no commit since v0.1.0 asks for a release`",
        "`skipped tag for crate 'core' — no changes since core-v0.1.0`",
    ] {
        assert!(page.contains(spelling), "the page quotes {spelling}");
    }
    let tmp = repo("single", "");
    let dir = checkout(&tmp);
    commit(&dir, "single", "ci: tidy #none");
    let lines = tag(&dir, &[]).skip_lines;
    assert_eq!(lines.len(), 1, "{lines:#?}");
    assert!(
        lines[0].ends_with(" carries #none, and no commit since v0.1.0 asks for a release"),
        "{lines:#?}"
    );
    let tmp = repo("per-crate", "");
    let lines = tag(&checkout(&tmp), &[]).skip_lines;
    assert!(
        lines.contains(&"skipped tag for crate 'core' — no changes since core-v0.1.0".to_string()),
        "{lines:#?}"
    );
}
