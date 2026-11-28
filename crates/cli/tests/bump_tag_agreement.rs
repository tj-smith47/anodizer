//! `anodizer bump` infers each crate's level the way `anodizer tag` decides
//! its bump: the same commit window, the same tokens, the none-token veto,
//! the conventional commits, `default_bump` and the pre-1.0 demotion. Each
//! layer is run through `tag --dry-run` and `bump --dry-run --output json`
//! on one repository, in a single crate, a lockstep workspace, crates tagged
//! on their own cadence and `workspaces:` groups, and the two must agree.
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

fn git(dir: &Path, args: &[&str]) {
    let out = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(dir)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com");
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

const MODES: [&str; 4] = ["single", "lockstep", "per-crate", "workspaces"];

fn crates_of(mode: &str) -> &'static [(&'static str, &'static str)] {
    match mode {
        "single" => &[("app", "v")],
        "lockstep" => &[("core", "v"), ("app", "v")],
        _ => &[("core", "core-v"), ("app", "app-v")],
    }
}

/// A repository in `mode` whose crates carry `version`, tagged at the first
/// commit when `tagged`, with `tag_section` appended to the config.
fn repo(mode: &str, version: &str, tagged: bool, tag_section: &str) -> TempDir {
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

/// A commit touching every crate.
fn commit(dir: &Path, mode: &str, subject: &str) {
    for (name, _) in crates_of(mode) {
        let file = dir.join(format!("{name}/src/main.rs"));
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
    if mode != "single" {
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
    }
}

/// The tag `name` was cut at in `mode`, at 0.1.0.
fn prev(mode: &str, name: &str) -> String {
    let (_, prefix) = crates_of(mode).iter().find(|(n, _)| *n == name).unwrap();
    format!("{prefix}0.1.0")
}

/// The reviewer's case: a `fix:` in the crates, then the none token on a
/// commit touching only `.github/ci.yml`. A lockstep workspace reads the
/// whole repository and sees the veto; a single crate at a path and a crate
/// tagged on its own cadence count only their own directory and release the
/// patch. bump reads the same windows.
#[test]
fn a_none_token_outside_the_crates_is_read_through_the_same_window_in_every_config_mode() {
    for mode in MODES {
        let tmp = repo(mode, "0.1.0", true, "");
        commit(tmp.path(), mode, "fix: a");
        commit_outside(tmp.path(), "ci: pin the runner image #none");
        let expected = match mode {
            "lockstep" => None,
            _ => Some("0.1.1"),
        };
        agree(tmp.path(), mode, &[], expected, "veto outside the crates");
    }
}

/// An untagged crate at 1.2.0 with a breaking change previews 2.0.0 under
/// the pre-1.0 demotion: the demotion reads the version the bump applies
/// to, never a missing tag as 0.x. tag cuts the manifest version as the
/// first tag, version_sync on or off.
#[test]
fn an_untagged_crate_at_one_point_x_is_not_demoted_in_every_config_mode() {
    for mode in MODES {
        let tmp = repo(mode, "1.2.0", false, "tag:\n  bump_minor_pre_major: true\n");
        commit(tmp.path(), mode, "feat!: drop the old flag");
        let bump = bump_plan(tmp.path(), mode, &[]);
        for (name, _) in crates_of(mode) {
            let row = &bump[*name];
            assert_eq!(row.level, "major", "[{mode}] {name}: {}", row.reason);
            assert_eq!(row.next.as_deref(), Some("2.0.0"), "[{mode}] {name}");
        }
        let tag = tag_plan(tmp.path(), mode, &[]);
        for (name, _) in crates_of(mode) {
            assert_eq!(
                tag[*name].as_deref(),
                Some("1.2.0"),
                "[{mode}] the first tag of {name} is its manifest version"
            );
        }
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
            "single" | "lockstep" => Some("0.2.0"),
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
