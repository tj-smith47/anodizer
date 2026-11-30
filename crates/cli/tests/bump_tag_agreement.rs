//! `anodizer bump` infers each crate's level the way `anodizer tag` decides
//! its bump: the same commit window, the same tokens, the none-token veto,
//! the conventional commits, `default_bump` and the pre-1.0 demotion. Each
//! layer is run through `tag --dry-run` and `bump --dry-run --output json`
//! on one repository, in a single crate, a lockstep workspace, crates tagged
//! on their own cadence, `workspaces:` groups and a repository whose config
//! has no `crates:` block, and the two must agree.
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                // Two repositories built alike get the same commit ids, so
                // the changelogs they render (which name short hashes) and
                // the trees holding them compare equal.
                .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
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
    String::from_utf8_lossy(&out.stdout).into_owned()
}

const MODES: [&str; 5] = ["single", "lockstep", "per-crate", "workspaces", "no-crates"];

fn crates_of(mode: &str) -> &'static [(&'static str, &'static str)] {
    match mode {
        "single" | "no-crates" => &[("app", "v")],
        "lockstep" => &[("core", "v"), ("app", "v")],
        _ => &[("core", "core-v"), ("app", "app-v")],
    }
}

/// A repository in `mode` whose crates carry `version`, tagged at the first
/// commit when `tagged`, with `tag_section` appended to the config.
fn repo(mode: &str, version: &str, tagged: bool, tag_section: &str) -> TempDir {
    if mode == "no-crates" {
        return no_crates_repo(version, tagged, tag_section);
    }
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let crates = crates_of(mode);
    let lockstep = mode == "lockstep";
    let mut yaml = String::from("version: 2\nproject_name: proj\n");
    let indent = if mode == "workspaces" { "      " } else { "  " };
    yaml.push_str(if mode == "workspaces" {
        "workspaces:\n"
    } else {
        "crates:\n"
    });
    for (name, prefix) in crates {
        std::fs::create_dir_all(dir.join(format!("{name}/src"))).unwrap();
        let version_line = if lockstep {
            "version.workspace = true".to_string()
        } else {
            format!("version = \"{version}\"")
        };
        std::fs::write(
            dir.join(format!("{name}/Cargo.toml")),
            format!("[package]\nname = \"{name}\"\n{version_line}\nedition = \"2021\"\n"),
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
        format!("\n[workspace.package]\nversion = \"{version}\"\n")
    } else {
        String::new()
    };
    std::fs::write(
        dir.join("Cargo.toml"),
        format!(
            "[workspace]\nmembers = [{}]\nresolver = \"2\"\n{package}",
            members.join(", ")
        ),
    )
    .unwrap();
    std::fs::write(dir.join(".anodizer.yaml"), yaml).unwrap();
    git(dir, &["init", "-q", "-b", "master"]);
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "initial"]);
    if tagged {
        let mut tags: Vec<String> = crates
            .iter()
            .map(|(_, p)| format!("{p}{version}"))
            .collect();
        tags.dedup();
        for tag in &tags {
            git(dir, &["tag", tag]);
        }
    }
    tmp
}

/// A package at the repository top and a config with no `crates:` block,
/// so the tag family is `tag.tag_prefix` (`v`) and the version is the root
/// package's.
fn no_crates_repo(version: &str, tagged: bool, tag_section: &str) -> TempDir {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("Cargo.toml"),
        format!("[package]\nname = \"app\"\nversion = \"{version}\"\nedition = \"2021\"\n\n[workspace]\n"),
    )
    .unwrap();
    std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(
        dir.join(".anodizer.yaml"),
        format!("version: 2\nproject_name: proj\n{tag_section}"),
    )
    .unwrap();
    git(dir, &["init", "-q", "-b", "master"]);
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "initial"]);
    if tagged {
        git(dir, &["tag", &format!("v{version}")]);
    }
    tmp
}

/// The source file of crate `name` in `mode`.
fn source_of(mode: &str, name: &str) -> String {
    if mode == "no-crates" {
        "src/main.rs".to_string()
    } else {
        format!("{name}/src/main.rs")
    }
}

/// A commit touching every crate.
fn commit(dir: &Path, mode: &str, subject: &str) {
    for (name, _) in crates_of(mode) {
        let file = dir.join(source_of(mode, name));
        let mut text = std::fs::read_to_string(&file).unwrap();
        text.push_str(&format!("// {subject}\n"));
        std::fs::write(&file, text).unwrap();
    }
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", subject]);
}

/// A commit touching only a file outside every crate.
fn commit_outside(dir: &Path, subject: &str) {
    std::fs::create_dir_all(dir.join(".github")).unwrap();
    let file = dir.join(".github/ci.yml");
    let mut text = std::fs::read_to_string(&file).unwrap_or_default();
    text.push_str(&format!("# {subject}\n"));
    std::fs::write(&file, text).unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", subject]);
}

fn run(dir: &Path, args: &[&str]) -> std::process::Output {
    let out = anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
        .args(args)
        .current_dir(dir)
        .env("NO_COLOR", "1")
        .env_remove("GITHUB_ACTIONS")
        .env_remove("CI")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?} failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// The version `tag --dry-run` would cut for each crate, `None` for a crate
/// it leaves untagged.
fn tag_plan(dir: &Path, mode: &str, extra: &[&str]) -> BTreeMap<String, Option<String>> {
    let mut args = vec!["tag", "--dry-run"];
    args.extend_from_slice(extra);
    let stdout = String::from_utf8_lossy(&run(dir, &args).stdout).to_string();
    let crates = crates_of(mode);
    if let Some(json) = stdout
        .lines()
        .find_map(|l| l.strip_prefix("anodizer-output versions="))
    {
        let versions: BTreeMap<String, String> = serde_json::from_str(json).unwrap();
        return crates
            .iter()
            .map(|(n, _)| (n.to_string(), versions.get(*n).cloned()))
            .collect();
    }
    let field = |key: &str| {
        stdout
            .lines()
            .find_map(|l| l.strip_prefix(key))
            .unwrap_or_else(|| panic!("no {key} in:\n{stdout}"))
            .to_string()
    };
    let planned = (field("part=") != "none").then(|| {
        let tag = field("new_tag=");
        tag.strip_prefix('v').unwrap_or(&tag).to_string()
    });
    crates
        .iter()
        .map(|(n, _)| (n.to_string(), planned.clone()))
        .collect()
}

struct BumpRow {
    level: String,
    next: Option<String>,
    reason: String,
}

/// Each crate's row of `bump --dry-run --output json`.
fn bump_plan(dir: &Path, mode: &str, extra: &[&str]) -> BTreeMap<String, BumpRow> {
    let mut args = vec!["bump", "--dry-run", "--output", "json"];
    if !matches!(mode, "single" | "no-crates") {
        args.push("--workspace");
    }
    args.extend_from_slice(extra);
    let out = run(dir, &args);
    let rows: serde_json::Value = serde_json::from_slice(&out.stdout).expect("bump json");
    rows.as_array()
        .unwrap()
        .iter()
        .map(|r| {
            let next = r["next"].as_str().unwrap().to_string();
            (
                r["crate"].as_str().unwrap().to_string(),
                BumpRow {
                    level: r["level"].as_str().unwrap().to_string(),
                    next: (next != "—").then_some(next),
                    reason: r["reason"].as_str().unwrap().to_string(),
                },
            )
        })
        .collect()
}

/// Run both commands and require every crate to get the same version from
/// each, and that version to be `expected`.
fn agree(
    dir: &Path,
    mode: &str,
    extra: &[&str],
    expected: Option<&str>,
    label: &str,
) -> BTreeMap<String, BumpRow> {
    let tag = tag_plan(dir, mode, extra);
    let bump = bump_plan(dir, mode, extra);
    for (name, _) in crates_of(mode) {
        let row = &bump[*name];
        assert_eq!(
            tag[*name].as_deref(),
            expected,
            "{label} [{mode}]: tag plans {:?} for {name}",
            tag[*name]
        );
        assert_eq!(
            row.next.as_deref(),
            expected,
            "{label} [{mode}]: bump previews {} ({}: {}) for {name}, tag plans {:?}",
            row.next.as_deref().unwrap_or("nothing"),
            row.level,
            row.reason,
            tag[*name]
        );
    }
    bump
}

#[test]
fn bump_and_tag_agree_on_every_layer_in_every_config_mode() {
    for mode in MODES {
        // A token wins over the conventional commits.
        let tmp = repo(mode, "0.1.0", true, "");
        commit(tmp.path(), mode, "fix: a");
        commit(tmp.path(), mode, "chore: widen it #minor");
        let rows = agree(tmp.path(), mode, &[], Some("0.2.0"), "token");
        for (name, row) in &rows {
            assert_eq!(row.level, "minor");
            assert_eq!(
                row.reason,
                format!("a minor token since {}", prev(mode, name))
            );
        }

        // The none token vetoes the inferred patch.
        let tmp = repo(mode, "0.1.0", true, "");
        commit(tmp.path(), mode, "fix: a");
        commit(tmp.path(), mode, "ci: pin the runner image #none");
        let rows = agree(tmp.path(), mode, &[], None, "veto");
        for row in rows.values() {
            assert_eq!(row.level, "skip");
            assert!(
                row.reason
                    .contains("carries #none, which holds back the patch release"),
                "veto [{mode}]: {}",
                row.reason
            );
        }

        // Conventional commits alone.
        let tmp = repo(mode, "0.1.0", true, "");
        commit(tmp.path(), mode, "fix: a");
        commit(tmp.path(), mode, "feat: b");
        let rows = agree(tmp.path(), mode, &[], Some("0.2.0"), "conventional");
        for row in rows.values() {
            assert_eq!(row.level, "minor");
        }

        // default_bump from the config, and from --default-bump.
        let tmp = repo(mode, "0.1.0", true, "tag:\n  default_bump: patch\n");
        commit(tmp.path(), mode, "chore: tidy");
        let rows = agree(tmp.path(), mode, &[], Some("0.1.1"), "default_bump");
        for (name, row) in &rows {
            assert_eq!(
                row.reason,
                format!("default_bump is patch since {}", prev(mode, name))
            );
        }
        agree(
            tmp.path(),
            mode,
            &["--default-bump", "minor"],
            Some("0.2.0"),
            "--default-bump",
        );

        // The pre-1.0 demotion holds a breaking change to a minor, and a
        // major default_bump too, and the reason says so.
        let demote = "tag:\n  bump_minor_pre_major: true\n";
        let tmp = repo(mode, "0.1.0", true, demote);
        commit(tmp.path(), mode, "feat!: drop the old flag");
        let rows = agree(tmp.path(), mode, &[], Some("0.2.0"), "demotion");
        for row in rows.values() {
            assert!(
                row.reason.ends_with(", held to minor before 1.0.0"),
                "demotion [{mode}]: {}",
                row.reason
            );
        }
        let tmp = repo(
            mode,
            "0.1.0",
            true,
            "tag:\n  bump_minor_pre_major: true\n  default_bump: major\n",
        );
        commit(tmp.path(), mode, "chore: tidy");
        let rows = agree(tmp.path(), mode, &[], Some("0.2.0"), "default demotion");
        for (name, row) in &rows {
            assert_eq!(
                row.reason,
                format!(
                    "default_bump is major since {}, held to minor before 1.0.0",
                    prev(mode, name)
                )
            );
        }

        // At 1.x nothing is demoted.
        let tmp = repo(mode, "1.2.0", true, demote);
        commit(tmp.path(), mode, "feat!: drop the old flag");
        agree(tmp.path(), mode, &[], Some("2.0.0"), "1.x breaking");

        // A manifest set by hand to exactly the version the commits ask
        // for: both cut it, at the level the commits name.
        let tmp = repo(mode, "0.1.0", true, "");
        for manifest in ["Cargo.toml", "core/Cargo.toml", "app/Cargo.toml"] {
            let path = tmp.path().join(manifest);
            if let Ok(body) = std::fs::read_to_string(&path) {
                std::fs::write(&path, body.replace("\"0.1.0\"", "\"0.2.0\"")).unwrap();
            }
        }
        commit(tmp.path(), mode, "feat: b");
        let rows = agree(
            tmp.path(),
            mode,
            &[],
            Some("0.2.0"),
            "manifest at the target",
        );
        let (stdout, _) = text(&run(tmp.path(), &tag_app(mode, &["--dry-run"])));
        assert_eq!(field(&stdout, "part="), Some("minor"), "[{mode}] {stdout}");
        for row in rows.values() {
            assert_eq!(row.level, "minor", "manifest at the target [{mode}]");
        }
    }
}

/// The tag `name` was cut at in `mode`, at 0.1.0.
fn prev(mode: &str, name: &str) -> String {
    let (_, prefix) = crates_of(mode).iter().find(|(n, _)| *n == name).unwrap();
    format!("{prefix}0.1.0")
}

/// The reviewer's case: a `fix:` in the crates, then the none token on a
/// commit touching only `.github/ci.yml`. A lockstep workspace and a
/// package with no `crates:` block read the whole repository and see the
/// veto; a single crate at a path and a crate
/// tagged on its own cadence count only their own directory and release the
/// patch. bump reads the same windows.
#[test]
fn a_none_token_outside_the_crates_is_read_through_the_same_window_in_every_config_mode() {
    for mode in MODES {
        let tmp = repo(mode, "0.1.0", true, "");
        commit(tmp.path(), mode, "fix: a");
        commit_outside(tmp.path(), "ci: pin the runner image #none");
        let expected = match mode {
            "lockstep" | "no-crates" => None,
            _ => Some("0.1.1"),
        };
        agree(tmp.path(), mode, &[], expected, "veto outside the crates");
    }
}

/// An untagged crate at 1.2.0 with a breaking change: tag cuts the manifest
/// version as the first tag and prints `part=initial`, and bump previews the
/// same version at level `initial`, naming the first-tag rule.
#[test]
fn an_untagged_crate_at_one_point_x_is_not_demoted_in_every_config_mode() {
    for mode in MODES {
        let tmp = repo(mode, "1.2.0", false, "tag:\n  bump_minor_pre_major: true\n");
        commit(tmp.path(), mode, "feat!: drop the old flag");
        let rows = agree(tmp.path(), mode, &[], Some("1.2.0"), "first tag");
        for (name, row) in &rows {
            assert_eq!(row.level, "initial", "[{mode}] {name}: {}", row.reason);
            assert!(
                row.reason.starts_with(
                    "no tag yet, so the first tag is 1.2.0 (the Cargo.toml version, ahead of initial_version); "
                ),
                "[{mode}] {name}: {}",
                row.reason
            );
        }
        let stdout =
            String::from_utf8_lossy(&run(tmp.path(), &["tag", "--dry-run"]).stdout).to_string();
        if !stdout.contains("anodizer-output versions=") {
            assert!(
                stdout.lines().any(|l| l == "part=initial"),
                "[{mode}]:\n{stdout}"
            );
        }
    }
    let page = anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/auto-tagging.md")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for quoted in [
        "`part=initial`",
        "with a Reason that starts `no tag yet, so the first tag is 1.2.0 (the Cargo.toml version, ahead of initial_version)`",
    ] {
        assert!(page.contains(quoted), "auto-tagging.md lost: {quoted}");
    }
}

/// An empty commit carrying a token asks for a release wherever the unit's
/// window is the whole repository: a crate at the top of the repository and
/// a lockstep workspace. A crate in its own directory counts only commits
/// that change its files, so the empty commit releases none of them.
#[test]
fn an_empty_release_commit_is_read_through_the_same_window_in_every_config_mode() {
    for mode in MODES {
        let tmp = if mode == "single" {
            root_crate_repo()
        } else {
            repo(mode, "0.1.0", true, "")
        };
        git(
            tmp.path(),
            &[
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "chore: release #minor",
            ],
        );
        let expected = match mode {
            "single" | "lockstep" | "no-crates" => Some("0.2.0"),
            _ => None,
        };
        agree(tmp.path(), mode, &[], expected, "empty release commit");
    }
}

/// A single crate at the top of the repository, listed with `path: .`,
/// tagged `v0.1.0`.
fn root_crate_repo() -> TempDir {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )
    .unwrap();
    std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(
        dir.join(".anodizer.yaml"),
        "version: 2\nproject_name: proj\ncrates:\n  - name: app\n    path: .\n    tag_template: \"v{{ Version }}\"\n",
    )
    .unwrap();
    git(dir, &["init", "-q", "-b", "master"]);
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "initial"]);
    git(dir, &["tag", "v0.1.0"]);
    tmp
}

/// Two crates at 0.1.0 releasing under one tag family, `g-v`, tagged
/// `g-v0.1.0`: a `workspaces:` group, or two `crates:` entries sharing the
/// family.
fn group_repo(shape: &str) -> TempDir {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let mut yaml = String::from("version: 2\nproject_name: proj\n");
    let indent = if shape == "workspaces" {
        yaml.push_str("workspaces:\n  - name: g\n    crates:\n");
        "      "
    } else {
        yaml.push_str("crates:\n");
        "  "
    };
    for name in ["core", "app"] {
        std::fs::create_dir_all(dir.join(format!("{name}/src"))).unwrap();
        std::fs::write(
            dir.join(format!("{name}/Cargo.toml")),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        )
        .unwrap();
        std::fs::write(dir.join(format!("{name}/src/main.rs")), "fn main() {}\n").unwrap();
        yaml.push_str(&format!(
            "{indent}- name: {name}\n{indent}  path: {name}\n{indent}  tag_template: \"g-v{{{{ Version }}}}\"\n"
        ));
    }
    std::fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"core\", \"app\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(dir.join(".anodizer.yaml"), yaml).unwrap();
    git(dir, &["init", "-q", "-b", "master"]);
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "initial"]);
    git(dir, &["tag", "g-v0.1.0"]);
    tmp
}

/// A commit that touches both crates of a group is one commit of the
/// group's window: bump's Reason and tag's skip line each count it once and
/// name it once.
#[test]
fn a_commit_touching_two_crates_of_one_group_is_counted_once() {
    for shape in ["workspaces", "per-crate"] {
        let tmp = group_repo(shape);
        let dir = tmp.path();
        commit(dir, shape, "fix: touch both");
        let rows = bump_plan(dir, shape, &[]);
        for (name, row) in &rows {
            assert_eq!(row.next.as_deref(), Some("0.1.1"), "[{shape}] {name}");
            assert!(
                row.reason
                    .starts_with("1 fix/perf/revert commit since g-v0.1.0"),
                "[{shape}] {name}: {}",
                row.reason
            );
        }
        commit(dir, shape, "ci: hold the release #none");
        let out = run(dir, &["tag", "--dry-run"]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(
                "which holds back the patch release 1 commit since g-v0.1.0 asks for (\"fix: touch both\")"
            ),
            "[{shape}]:\n{stderr}"
        );
    }
}

/// A config in a subdirectory of the repository reads only the commits
/// that touch that subdirectory, whether its package is listed with
/// `path: .` or the config has no `crates:` block: an empty release commit
/// and a commit outside it ask for nothing, and a commit inside it does.
#[test]
fn a_config_below_the_repository_top_reads_only_its_own_directory() {
    for crates in [
        "crates:\n  - name: app\n    path: .\n    tag_template: \"v{{ Version }}\"\n",
        "",
    ] {
        let tmp = TempDir::new().unwrap();
        let top = tmp.path();
        let dir = top.join("sub");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        )
        .unwrap();
        std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(
            dir.join(".anodizer.yaml"),
            format!("version: 2\nproject_name: proj\n{crates}"),
        )
        .unwrap();
        git(top, &["init", "-q", "-b", "master"]);
        git(top, &["add", "-A"]);
        git(top, &["commit", "-q", "-m", "initial"]);
        git(top, &["tag", "v0.1.0"]);
        git(
            top,
            &[
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "chore: release #minor",
            ],
        );
        commit_outside(top, "feat: outside the project #minor");
        let mode = if crates.is_empty() {
            "no-crates"
        } else {
            "single"
        };
        agree(&dir, mode, &[], None, "below the repository top");
        std::fs::write(dir.join("src/main.rs"), "fn main() { }\n").unwrap();
        git(top, &["add", "-A"]);
        git(top, &["commit", "-q", "-m", "fix: inside the project"]);
        agree(&dir, mode, &[], Some("0.1.1"), "below the repository top");
    }
}

/// A lockstep workspace whose config sits below the repository top reads
/// the commits under its own directory: an empty release commit and a
/// commit outside the directory ask for nothing, a commit to a crate or to
/// the workspace manifest is read, for `tag` and `bump` alike.
#[test]
fn a_lockstep_config_below_the_repository_top_reads_only_its_own_directory() {
    let tmp = TempDir::new().unwrap();
    let top = tmp.path();
    let dir = top.join("sub");
    let mut yaml = String::from("version: 2\nproject_name: proj\ncrates:\n");
    for (name, _) in crates_of("lockstep") {
        std::fs::create_dir_all(dir.join(format!("{name}/src"))).unwrap();
        std::fs::write(
            dir.join(format!("{name}/Cargo.toml")),
            format!("[package]\nname = \"{name}\"\nversion.workspace = true\nedition = \"2021\"\n"),
        )
        .unwrap();
        std::fs::write(dir.join(format!("{name}/src/main.rs")), "fn main() {}\n").unwrap();
        yaml.push_str(&format!(
            "  - name: {name}\n    path: {name}\n    tag_template: \"v{{{{ Version }}}}\"\n"
        ));
    }
    let manifest = "[workspace]\nmembers = [\"core\", \"app\"]\nresolver = \"2\"\n\n[workspace.package]\nversion = \"0.1.0\"\n";
    std::fs::write(dir.join("Cargo.toml"), manifest).unwrap();
    std::fs::write(dir.join(".anodizer.yaml"), yaml).unwrap();
    git(top, &["init", "-q", "-b", "master"]);
    git(top, &["add", "-A"]);
    git(top, &["commit", "-q", "-m", "initial"]);
    git(top, &["tag", "v0.1.0"]);
    git(
        top,
        &[
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "chore: release #minor",
        ],
    );
    commit_outside(top, "feat: outside the project #minor");
    agree(
        &dir,
        "lockstep",
        &[],
        None,
        "lockstep below the repository top",
    );

    std::fs::write(dir.join("Cargo.toml"), format!("{manifest}# a\n")).unwrap();
    git(top, &["add", "-A"]);
    git(top, &["commit", "-q", "-m", "fix: the workspace manifest"]);
    agree(
        &dir,
        "lockstep",
        &[],
        Some("0.1.1"),
        "lockstep below the repository top, manifest",
    );

    commit(&dir, "lockstep", "feat: inside a crate");
    agree(
        &dir,
        "lockstep",
        &[],
        Some("0.2.0"),
        "lockstep below the repository top, crate",
    );
}

/// `--changelog` over a config with no `changelog:` block, or one with
/// `skip: true`, warns once in `tag` and `bump --commit`, dry run or not;
/// with a block, the bump commit carries the changelog in every config mode,
/// a config with no `crates:` block included.
#[test]
fn the_changelog_flag_writes_the_changelog_or_says_why_not_in_every_config_mode() {
    const WITHOUT_BLOCK: &str = "--changelog renders no changelog: the config has no changelog: block; add one to write CHANGELOG.md in the bump commit";
    const SKIPPED: &str = "--changelog renders no changelog: changelog.skip is true; remove it to write CHANGELOG.md in the bump commit";
    let sync = "    version_sync:\n      enabled: true\n";
    for mode in MODES {
        for (section, warning) in [
            ("", Some(WITHOUT_BLOCK)),
            ("changelog:\n  skip: true\n", Some(SKIPPED)),
            ("changelog: {}\n", None),
        ] {
            let label = format!("[{mode}] {section:?}");
            let tmp = repo(mode, "0.1.0", true, section);
            let dir = tmp.path();
            if mode == "single" {
                let path = dir.join(".anodizer.yaml");
                let yaml = std::fs::read_to_string(&path).unwrap().replace(
                    "tag_template: \"v{{ Version }}\"\n",
                    &format!("tag_template: \"v{{{{ Version }}}}\"\n{sync}"),
                );
                std::fs::write(&path, yaml).unwrap();
                git(dir, &["commit", "-q", "-am", "chore: sync the version"]);
            }
            commit(dir, mode, "fix: a");
            let mut bump = vec!["bump", "--commit", "--changelog", "--dry-run"];
            if !matches!(mode, "single" | "no-crates") {
                bump.push("--workspace");
            }
            for args in [
                vec!["tag", "--changelog", "--dry-run"],
                bump,
                vec!["tag", "--changelog"],
            ] {
                let stderr = String::from_utf8_lossy(&run(dir, &args).stderr).to_string();
                let shown = [WITHOUT_BLOCK, SKIPPED]
                    .iter()
                    .map(|w| stderr.matches(w).count())
                    .sum::<usize>();
                match warning {
                    Some(w) => assert!(
                        stderr.matches(w).count() == 1 && shown == 1,
                        "{label} {args:?}: one warning expected:\n{stderr}"
                    ),
                    None => assert_eq!(shown, 0, "{label} {args:?}:\n{stderr}"),
                }
            }
            let files = git(dir, &["show", "--name-only", "--format=", "HEAD"]);
            // A run that cuts nothing prints its skip line and no warning.
            let idle = run(dir, &["tag", "--changelog", "--dry-run"]);
            let idle_err = String::from_utf8_lossy(&idle.stderr).to_string();
            assert!(
                String::from_utf8_lossy(&idle.stdout).contains("part=none")
                    || String::from_utf8_lossy(&idle.stdout).contains("crates=[]"),
                "{label}: the re-run cuts nothing:\n{idle_err}"
            );
            assert!(
                !idle_err.contains("--changelog renders no changelog"),
                "{label}: a run that cuts nothing warns:\n{idle_err}"
            );
            assert_eq!(
                files.lines().any(|f| f == "CHANGELOG.md"),
                warning.is_none(),
                "{label}: the bump commit's files:\n{files}"
            );
            for file in files.lines().filter(|f| f.ends_with("CHANGELOG.md")) {
                let text = std::fs::read_to_string(dir.join(file)).unwrap();
                let lines: Vec<&str> = text.lines().collect();
                let headings: Vec<usize> = (0..lines.len())
                    .filter(|&i| lines[i].starts_with("## [") && lines[i].contains("] - "))
                    .collect();
                assert!(
                    !headings.is_empty(),
                    "{label}: no release heading in {file}:\n{text}"
                );
                for i in headings {
                    assert_eq!(
                        lines.get(i + 1).copied(),
                        Some(""),
                        "{label}: {file} has no blank line after {}:\n{text}",
                        lines[i]
                    );
                }
            }
        }
    }
    // The page quotes both warnings as the binary prints them; its other two
    // Warning lines are held by
    // `the_writeback_refusals_quoted_in_the_auto_tagging_docs_are_what_tag_and_bump_print`.
    let page = anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/auto-tagging.md");
    let quoted: Vec<&str> = page
        .lines()
        .filter_map(|l| l.trim_start().strip_prefix("Warning "))
        .collect();
    assert_eq!(quoted.len(), 4, "the page quotes four Warning lines");
    let flag_lines: Vec<&str> = quoted
        .into_iter()
        .filter(|l| l.starts_with("--changelog "))
        .collect();
    assert_eq!(flag_lines, [WITHOUT_BLOCK, SKIPPED]);
}

fn run_any(dir: &Path, args: &[&str]) -> std::process::Output {
    anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
        .args(args)
        .current_dir(dir)
        .env("NO_COLOR", "1")
        .env_remove("GITHUB_ACTIONS")
        .env_remove("CI")
        .output()
        .unwrap()
}

fn text(out: &std::process::Output) -> (String, String) {
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// A bare repository named `origin` of `dir`, holding its branch and tags.
fn with_origin(dir: &Path) -> TempDir {
    let bare = TempDir::new().unwrap();
    git(bare.path(), &["init", "-q", "--bare", "-b", "master"]);
    git(
        dir,
        &["remote", "add", "origin", bare.path().to_str().unwrap()],
    );
    git(dir, &["push", "-q", "origin", "master", "--tags"]);
    bare
}

/// `version_sync` on for the single crate, so `tag` writes its manifest and
/// commits, as it does in the other modes.
fn sync_single(dir: &Path, mode: &str) {
    if mode != "single" {
        return;
    }
    let path = dir.join(".anodizer.yaml");
    let yaml = std::fs::read_to_string(&path).unwrap().replace(
        "tag_template: \"v{{ Version }}\"\n",
        "tag_template: \"v{{ Version }}\"\n    version_sync:\n      enabled: true\n",
    );
    std::fs::write(&path, yaml).unwrap();
    git(dir, &["commit", "-q", "-am", "chore: sync the version"]);
}

/// The manifest holding `app`'s version in `mode`.
fn app_manifest(mode: &str) -> &'static str {
    match mode {
        "lockstep" | "no-crates" => "Cargo.toml",
        _ => "app/Cargo.toml",
    }
}

/// Set `app`'s version (the shared one in lockstep) to `version` and commit.
fn set_app_version(dir: &Path, mode: &str, from: &str, version: &str) {
    let path = dir.join(app_manifest(mode));
    let body = std::fs::read_to_string(&path).unwrap().replace(
        &format!("version = \"{from}\""),
        &format!("version = \"{version}\""),
    );
    std::fs::write(&path, body).unwrap();
    git(
        dir,
        &["commit", "-q", "-am", "chore: set the version by hand"],
    );
}

/// The `tag` arguments that cut `app` in `mode`: the bare command where one
/// tag family is cut, `--crate app` where each crate tags on its own.
fn tag_app<'a>(mode: &str, extra: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec!["tag"];
    if matches!(mode, "per-crate" | "workspaces") {
        args.extend(["--crate", "app"]);
    }
    args.extend_from_slice(extra);
    args
}

fn field<'a>(stdout: &'a str, key: &str) -> Option<&'a str> {
    stdout.lines().find_map(|l| l.strip_prefix(key))
}

/// `tag --crate core` in a group sharing one tag cuts what the bare `tag`
/// cuts: the whole group moves, the commit carries the same tree (the
/// changelog included) and one line names the group's crates.
#[test]
fn a_crate_tag_in_a_shared_group_cuts_what_the_bare_tag_cuts() {
    for shape in ["workspaces", "per-crate"] {
        let build = || {
            let tmp = group_repo(shape);
            let dir = tmp.path();
            let path = dir.join(".anodizer.yaml");
            let mut yaml = std::fs::read_to_string(&path).unwrap();
            yaml.push_str("changelog: {}\n");
            std::fs::write(&path, yaml).unwrap();
            git(dir, &["commit", "-q", "-am", "chore: write a changelog"]);
            let file = dir.join("app/src/main.rs");
            std::fs::write(&file, "fn main() { }\n").unwrap();
            git(dir, &["commit", "-q", "-am", "feat: app only"]);
            tmp
        };
        let bare = build();
        let one = build();
        run(bare.path(), &["tag", "--changelog"]);
        let out = run(one.path(), &["tag", "--crate", "core", "--changelog"]);
        let (stdout, stderr) = text(&out);
        assert_eq!(
            field(&stdout, "new_tag="),
            Some("g-v0.2.0"),
            "[{shape}] {stdout}"
        );
        assert_eq!(field(&stdout, "part="), Some("minor"), "[{shape}] {stdout}");
        assert_eq!(
            stderr.matches("tagging 'core' with its group (").count(),
            1,
            "[{shape}] {stderr}"
        );
        for args in [
            &["ls-tree", "-r", "HEAD"][..],
            &["tag", "--points-at", "HEAD"][..],
            &["log", "--format=%s", "-1"][..],
        ] {
            assert_eq!(
                git(bare.path(), args),
                git(one.path(), args),
                "[{shape}] git {args:?} differs between the bare tag and tag --crate core"
            );
        }
    }
}

/// A manifest set ahead of the newest tag by hand is cut at its own version
/// with `part=manifest`, `bump` previews the same level, and the bump commit
/// carries the changelog although the version file is already right.
#[test]
fn a_manifest_ahead_of_the_tag_is_cut_as_manifest_with_its_changelog_in_every_config_mode() {
    for mode in MODES {
        let tmp = repo(mode, "0.1.0", true, "changelog: {}\n");
        let dir = tmp.path();
        sync_single(dir, mode);
        set_app_version(dir, mode, "0.1.0", "0.3.0");
        let rows = bump_plan(dir, mode, &[]);
        assert_eq!(
            rows["app"].level, "manifest",
            "[{mode}] {}",
            rows["app"].reason
        );
        assert_eq!(rows["app"].next.as_deref(), Some("0.3.0"), "[{mode}]");
        let before = git(dir, &["rev-parse", "HEAD"]);
        let out = run(dir, &tag_app(mode, &["--changelog"]));
        let (stdout, _) = text(&out);
        assert_eq!(
            field(&stdout, "part="),
            Some("manifest"),
            "[{mode}] {stdout}"
        );
        let prefix = crates_of(mode).iter().find(|(n, _)| *n == "app").unwrap().1;
        assert_eq!(
            field(&stdout, "new_tag="),
            Some(format!("{prefix}0.3.0").as_str()),
            "[{mode}]"
        );
        assert_ne!(
            before,
            git(dir, &["rev-parse", "HEAD"]),
            "[{mode}] no bump commit"
        );
        let files = git(dir, &["show", "--name-only", "--format=", "HEAD"]);
        assert!(
            files.lines().any(|f| f.ends_with("CHANGELOG.md")),
            "[{mode}] the bump commit's files:\n{files}"
        );
    }
}

/// A tag at HEAD that the remote does not hold collides once the run would
/// move HEAD: a writeback that changes only the changelog moves it, and a
/// run that writes nothing does not.
#[test]
fn a_changelog_only_writeback_moves_head_past_an_unpushed_tag_in_every_config_mode() {
    for mode in MODES {
        let tmp = repo(mode, "0.1.0", true, "changelog: {}\n");
        let dir = tmp.path();
        sync_single(dir, mode);
        let _origin = with_origin(dir);
        set_app_version(dir, mode, "0.1.0", "0.1.1");
        let prefix = crates_of(mode).iter().find(|(n, _)| *n == "app").unwrap().1;
        git(dir, &["tag", &format!("{prefix}0.1.1")]);
        let refusal = "already exists in this clone and the remote 'origin' does not hold it";
        let (_, quiet) = text(&run(dir, &tag_app(mode, &["--dry-run"])));
        assert!(
            !quiet.contains(refusal),
            "[{mode}] no write, no collision:\n{quiet}"
        );
        let (_, moving) = text(&run(dir, &tag_app(mode, &["--changelog", "--dry-run"])));
        assert!(
            moving.contains(refusal),
            "[{mode}] the changelog moves HEAD:\n{moving}"
        );
    }
}

/// A family tag only the remote holds is fetched when its commit is here
/// and the run plans from it; when its commit is not, the run stops naming
/// `git fetch --tags`. Neither plans a first tag.
#[test]
fn a_tag_only_the_remote_holds_is_fetched_or_named_in_every_config_mode() {
    for mode in MODES {
        let prefix = crates_of(mode).iter().find(|(n, _)| *n == "app").unwrap().1;
        let tmp = repo(mode, "0.1.0", true, "");
        let work = tmp.path();
        let origin = with_origin(work);
        let clone_dir = TempDir::new().unwrap();
        git(
            clone_dir.path(),
            &[
                "clone",
                "-q",
                "--no-tags",
                origin.path().to_str().unwrap(),
                "c",
            ],
        );
        let clone = clone_dir.path().join("c");
        commit(work, mode, "fix: published elsewhere");
        let tag = format!("{prefix}0.1.1");
        git(work, &["tag", &tag]);
        git(work, &["push", "-q", "origin", &tag]);

        let out = run_any(&clone, &tag_app(mode, &["--dry-run"]));
        let (stdout, stderr) = text(&out);
        assert!(
            !out.status.success(),
            "[{mode}] planned without the remote tag:\n{stdout}"
        );
        assert!(
            stderr.contains("git fetch --tags origin"),
            "[{mode}] {stderr}"
        );
        assert!(!stdout.contains("part=initial"), "[{mode}] {stdout}");

        git(work, &["push", "-q", "origin", "master"]);
        git(
            &clone,
            &["pull", "-q", "--no-tags", "--ff-only", "origin", "master"],
        );
        commit(&clone, mode, "fix: after the remote tag");
        let (stdout, stderr) = text(&run(&clone, &tag_app(mode, &["--dry-run"])));
        assert_eq!(
            field(&stdout, "new_tag="),
            Some(format!("{prefix}0.1.2").as_str()),
            "[{mode}] {stdout}\n{stderr}"
        );
        assert_eq!(field(&stdout, "part="), Some("patch"), "[{mode}]");

        // No rehearsal writes a ref: the tag is read at the commit the
        // listing names. A real run fetches that one tag and nothing else.
        git(work, &["tag", "zz-unrelated"]);
        git(work, &["push", "-q", "origin", "zz-unrelated"]);
        let refs_before = git(&clone, &["for-each-ref"]);
        let rows = bump_plan(&clone, mode, &[]);
        assert_eq!(
            rows["app"].next.as_deref(),
            Some("0.1.2"),
            "[{mode}] bump planned from another base"
        );
        run_any(&clone, &["check", "config"]);
        assert_eq!(
            git(&clone, &["for-each-ref"]),
            refs_before,
            "[{mode}] a dry run wrote a ref"
        );
        let (stdout, stderr) = text(&run(&clone, &tag_app(mode, &[])));
        assert_eq!(
            field(&stdout, "new_tag="),
            Some(format!("{prefix}0.1.2").as_str()),
            "[{mode}] {stdout}\n{stderr}"
        );
        let tags = git(&clone, &["tag"]);
        assert!(tags.lines().any(|t| t == tag), "[{mode}] {tags}");
        assert!(!tags.contains("zz-unrelated"), "[{mode}] {tags}");
    }
}

/// Under `tag_context: branch` a tag only the remote holds on another
/// branch is no base, and no rehearsal or real run fetches it.
#[test]
fn a_remote_tag_on_another_branch_is_no_base_under_branch_context() {
    let tmp = repo("single", "0.1.0", true, "tag:\n  tag_context: branch\n");
    let work = tmp.path();
    let origin = with_origin(work);
    let clone_dir = TempDir::new().unwrap();
    git(
        clone_dir.path(),
        &[
            "clone",
            "-q",
            "--no-tags",
            origin.path().to_str().unwrap(),
            "c",
        ],
    );
    let clone = clone_dir.path().join("c");
    git(&clone, &["fetch", "-q", "--tags", "origin"]);
    git(work, &["checkout", "-q", "-b", "side"]);
    commit(work, "single", "fix: on the side branch");
    git(work, &["tag", "v0.5.0"]);
    git(work, &["push", "-q", "origin", "side", "v0.5.0"]);
    git(&clone, &["fetch", "-q", "--no-tags", "origin", "side"]);
    commit(&clone, "single", "fix: on master");
    let (stdout, stderr) = text(&run(&clone, &["tag", "--dry-run"]));
    assert_eq!(
        field(&stdout, "old_tag="),
        Some("v0.1.0"),
        "{stdout}\n{stderr}"
    );
    assert_eq!(field(&stdout, "new_tag="), Some("v0.1.1"), "{stdout}");
    let (stdout, _) = text(&run(&clone, &["tag"]));
    assert_eq!(field(&stdout, "new_tag="), Some("v0.1.1"), "{stdout}");
    let tags = git(&clone, &["tag"]);
    assert!(!tags.lines().any(|t| t == "v0.5.0"), "{tags}");
}

/// The release workflow's `tag --push --changelog` in a lockstep workspace
/// plans from the newest tag with the bump the commits ask for.
#[test]
fn the_lockstep_push_flow_plans_from_the_newest_tag_with_a_bump_level() {
    let tmp = repo("lockstep", "0.30.0", true, "changelog: {}\n");
    let dir = tmp.path();
    let origin = with_origin(dir);
    commit(dir, "lockstep", "feat: a feature");
    let (stdout, stderr) = text(&run(dir, &["tag", "--push", "--changelog"]));
    assert_eq!(
        field(&stdout, "old_tag="),
        Some("v0.30.0"),
        "{stdout}\n{stderr}"
    );
    assert_eq!(field(&stdout, "new_tag="), Some("v0.31.0"), "{stdout}");
    assert_eq!(field(&stdout, "part="), Some("minor"), "{stdout}");
    assert!(git(origin.path(), &["tag"]).lines().any(|t| t == "v0.31.0"));
    let files = git(dir, &["show", "--name-only", "--format=", "HEAD"]);
    assert!(files.lines().any(|f| f == "CHANGELOG.md"), "{files}");
}

/// Every `CHANGELOG.md` the commit at HEAD holds, by path.
fn changelogs(dir: &Path) -> BTreeMap<String, String> {
    git(dir, &["ls-files", "--", "*CHANGELOG.md"])
        .lines()
        .map(|f| (f.to_string(), std::fs::read_to_string(dir.join(f)).unwrap()))
        .collect()
}

/// No `## [<version>]` heading appears twice in any changelog.
fn assert_one_section_per_version(mode: &str, logs: &BTreeMap<String, String>) {
    assert!(!logs.is_empty(), "[{mode}] no changelog written");
    for (path, body) in logs {
        let headings: Vec<&str> = body
            .lines()
            .filter(|l| l.starts_with("## ["))
            .map(|l| l.split(']').next().unwrap())
            .collect();
        let unique: std::collections::BTreeSet<&&str> = headings.iter().collect();
        assert_eq!(
            unique.len(),
            headings.len(),
            "[{mode}] {path} repeats a section:\n{body}"
        );
        assert!(
            body.starts_with("# Changelog\n\n## ["),
            "[{mode}] {path} has no blank line after its title:\n{body}"
        );
    }
}

/// A re-run of `tag --changelog` over its own output changes nothing: the
/// second `--no-push` run and the `--push` run after it reuse the tag at
/// HEAD, make no second bump commit and leave every changelog as the first
/// run wrote it. The re-cut recipe (the remote tag deleted, a new commit
/// pushed) refreshes the version's one section with the new entries.
#[test]
fn a_rerun_of_the_changelog_writeback_changes_nothing_in_every_config_mode() {
    for mode in MODES {
        let tmp = repo(mode, "0.1.0", true, "changelog: {}\n");
        let dir = tmp.path();
        std::fs::write(dir.join("CHANGELOG.md"), "# Changelog\n").unwrap();
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "-m", "docs: start the changelog"]);
        sync_single(dir, mode);
        let origin = with_origin(dir);
        commit(dir, mode, "fix: first entry");
        let prefix = crates_of(mode).iter().find(|(n, _)| *n == "app").unwrap().1;
        let tag = format!("{prefix}0.1.1");

        run(dir, &tag_app(mode, &["--no-push", "--changelog"]));
        let commits = git(dir, &["rev-list", "--count", "HEAD"]);
        let first = changelogs(dir);
        assert_one_section_per_version(mode, &first);

        for flags in [["--no-push", "--changelog"], ["--push", "--changelog"]] {
            let (stdout, stderr) = text(&run(dir, &tag_app(mode, &flags)));
            assert_eq!(
                git(dir, &["rev-list", "--count", "HEAD"]),
                commits,
                "[{mode}] {flags:?} made a second bump commit:\n{stdout}\n{stderr}"
            );
            assert_eq!(
                changelogs(dir),
                first,
                "[{mode}] {flags:?} changed a changelog"
            );
            assert!(
                stderr.contains("points at HEAD; reusing it"),
                "[{mode}] {flags:?}:\n{stderr}"
            );
            assert!(
                !stderr.contains("in this clone only"),
                "[{mode}] {flags:?} warned about the tag it reuses:\n{stderr}"
            );
        }
        assert!(
            git(origin.path(), &["tag"]).lines().any(|t| t == tag),
            "[{mode}] the push run did not push {tag}"
        );

        git(dir, &["push", "-q", "origin", "--delete", &tag]);
        git(dir, &["tag", "-d", &tag]);
        commit(dir, mode, "fix: recut entry");
        git(dir, &["push", "-q", "origin", "master"]);
        run(dir, &tag_app(mode, &["--push", "--changelog"]));
        let recut = changelogs(dir);
        assert_one_section_per_version(mode, &recut);
        assert!(
            recut.values().any(|b| b.contains("recut entry")),
            "[{mode}] the re-cut section lacks the new entry: {recut:?}"
        );
    }
}

/// Whether `mode` keeps one root changelog shared by tag families, whose
/// released sections are named by the full tag.
fn multitrack(mode: &str) -> bool {
    matches!(mode, "per-crate" | "workspaces")
}

/// A repository in `mode` holding `changelog` as its root `CHANGELOG.md`
/// and one `fix:` commit to release, `app` cut by `tag --no-push
/// --changelog` once; returns it with the commit count after that run.
fn cut_over_changelog(mode: &str, changelog: &str) -> (TempDir, String) {
    let tmp = repo(mode, "0.1.0", true, "changelog: {}\n");
    let dir = tmp.path();
    std::fs::write(dir.join("CHANGELOG.md"), changelog).unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "docs: start the changelog"]);
    sync_single(dir, mode);
    commit(dir, mode, "fix: first entry");
    run(dir, &tag_app(mode, &["--no-push", "--changelog"]));
    let commits = git(dir, &["rev-list", "--count", "HEAD"]);
    (tmp, commits)
}

/// Re-runs of `tag --no-push --changelog` (the tag kept at HEAD, then
/// deleted) leave every changelog as `first` and make no second bump commit.
fn assert_reruns_converge(dir: &Path, mode: &str, commits: &str, first: &BTreeMap<String, String>) {
    let tag = format!(
        "{}0.1.1",
        crates_of(mode).iter().find(|(n, _)| *n == "app").unwrap().1
    );
    for delete in [false, true] {
        if delete {
            git(dir, &["tag", "-d", &tag]);
        }
        let (stdout, stderr) = text(&run(dir, &tag_app(mode, &["--no-push", "--changelog"])));
        assert_eq!(
            git(dir, &["rev-list", "--count", "HEAD"]),
            commits,
            "[{mode}] a re-run (tag deleted: {delete}) made a second bump commit:\n{stdout}\n{stderr}"
        );
        assert_eq!(
            &changelogs(dir),
            first,
            "[{mode}] a re-run (tag deleted: {delete}) changed a changelog"
        );
    }
}

/// A curated `## [Unreleased]` note survives the cut and its re-runs, in an
/// LF and a CRLF file: the re-render keeps every line it did not write, keeps
/// the file's line ending, and a re-run that changes nothing commits nothing.
#[test]
fn a_curated_unreleased_note_survives_the_cut_and_every_rerun_in_every_config_mode() {
    for mode in MODES {
        for crlf in [false, true] {
            let note = "- Hand-written note about the fix.";
            let mut changelog = if multitrack(mode) {
                format!("# Changelog\n\n## [Unreleased]\n\n### app\n\n{note}\n")
            } else {
                format!("# Changelog\n\n## [Unreleased]\n\n### Fixed\n\n{note}\n")
            };
            if crlf {
                changelog = changelog.replace('\n', "\r\n");
            }
            let (tmp, commits) = cut_over_changelog(mode, &changelog);
            let dir = tmp.path();
            let first = changelogs(dir);
            let root = &first["CHANGELOG.md"];
            assert!(
                root.contains(note),
                "[{mode}] crlf {crlf}: the note was dropped:\n{root}"
            );
            assert!(
                root.lines()
                    .any(|l| l.trim_end().starts_with("## [0.1.1] - ")
                        || l.trim_end().starts_with("## [app-v0.1.1] - ")),
                "[{mode}] crlf {crlf}: no released section:\n{root}"
            );
            if crlf {
                assert!(
                    !root.replace("\r\n", "").contains('\n'),
                    "[{mode}] a CRLF changelog was written with a bare LF: {root:?}"
                );
            } else {
                assert_one_section_per_version(mode, &first);
            }
            assert_reruns_converge(dir, mode, &commits, &first);
        }
    }
}

/// A same-version section written by hand before the cut keeps its text and
/// gains only the entries it does not list, its date set to the cut's; the
/// re-runs change nothing.
#[test]
fn a_hand_written_same_version_section_keeps_its_text_in_every_config_mode() {
    for mode in MODES {
        let name = if multitrack(mode) {
            "app-v0.1.1"
        } else {
            "0.1.1"
        };
        let changelog =
            format!("# Changelog\n\n## [{name}] - 2001-01-01\n\nHand-written release notes.\n");
        let (tmp, commits) = cut_over_changelog(mode, &changelog);
        let dir = tmp.path();
        let first = changelogs(dir);
        let root = &first["CHANGELOG.md"];
        assert!(
            root.contains("Hand-written release notes.\n"),
            "[{mode}] the notes were dropped:\n{root}"
        );
        assert!(
            root.contains("first entry"),
            "[{mode}] the generated entry was not added:\n{root}"
        );
        assert_eq!(
            root.matches(&format!("## [{name}]")).count(),
            1,
            "[{mode}]:\n{root}"
        );
        assert!(
            !root.contains("2001-01-01"),
            "[{mode}] the date was not refreshed:\n{root}"
        );
        assert_reruns_converge(dir, mode, &commits, &first);
    }
}
