//! A path a message prints is spelled so the operator finds it from the
//! directory the command was typed in: a path the config wrote prints as
//! written when the run starts in the config's directory, and as the
//! absolute path when `-f` names the config from somewhere else.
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
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) {
    let mut all = vec!["-c", "user.name=Test", "-c", "user.email=test@example.com"];
    all.extend_from_slice(args);
    run_git(dir, &all);
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn package(dir: &Path, name: &str, version: &str) {
    write(
        &dir.join("Cargo.toml"),
        &format!("[package]\nname = \"{name}\"\n{version}\nedition = \"2021\"\n"),
    );
    write(&dir.join("src/main.rs"), "fn main() {}\n");
}

/// A repository in one config mode, committed and tagged, and the extra
/// arguments its release takes.
fn repo_in(mode: &str, dir: &Path) -> Vec<&'static str> {
    repo_with(mode, dir, "")
}

/// [`repo_in`] with `extra` appended to the config.
fn repo_with(mode: &str, dir: &Path, extra: &str) -> Vec<&'static str> {
    let (config, tags, args): (&str, &[&str], Vec<&'static str>) = match mode {
        "single crate" => {
            package(dir, "app", "version = \"1.0.0\"");
            (
                "crates:\n  - name: app\n    path: .\n    tag_template: \"v{{ .Version }}\"\n",
                &["v1.0.0"],
                vec![],
            )
        }
        "lockstep" => {
            write(
                &dir.join("Cargo.toml"),
                "[workspace]\nmembers = [\"app\", \"core\"]\nresolver = \"2\"\n\n[workspace.package]\nversion = \"1.0.0\"\n",
            );
            package(&dir.join("app"), "app", "version.workspace = true");
            package(&dir.join("core"), "core", "version.workspace = true");
            (
                "crates:\n  - name: app\n    path: app\n  - name: core\n    path: core\n",
                &["v1.0.0"],
                vec![],
            )
        }
        "per-crate" => {
            write(
                &dir.join("Cargo.toml"),
                "[workspace]\nmembers = [\"app\", \"core\"]\nresolver = \"2\"\n",
            );
            package(&dir.join("app"), "app", "version = \"1.0.0\"");
            package(&dir.join("core"), "core", "version = \"1.0.0\"");
            (
                "crates:\n  - name: app\n    path: app\n    tag_template: \"app-v{{ .Version }}\"\n  - name: core\n    path: core\n    tag_template: \"core-v{{ .Version }}\"\n",
                &["app-v1.0.0", "core-v1.0.0"],
                vec!["--crate", "app"],
            )
        }
        other => panic!("no config mode {other}"),
    };
    write(&dir.join(".anodizer.yaml"), &format!("{config}{extra}"));
    write(&dir.join(".gitignore"), "dist/\ntarget/\n");
    git(dir, &["init", "-q", "-b", "master"]);
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "feat: first"]);
    for tag in tags {
        git(dir, &["tag", tag]);
    }
    args
}

/// `anodizer <args>` started in `cwd`: whether it succeeded and every line
/// it printed, each `\\` read as `/`.
fn anodizer(cwd: &Path, args: &[&str]) -> (bool, Vec<String>) {
    let out = anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
        .args(args)
        .current_dir(cwd)
        .env("NO_COLOR", "1")
        .env_remove("GITHUB_TOKEN")
        .env_remove("GITHUB_ACTIONS")
        .env_remove("GITHUB_REF_NAME")
        .env_remove("ANODIZER_CURRENT_TAG")
        .env_remove("CI")
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (
        out.status.success(),
        text.lines().map(|l| l.trim().replace('\\', "/")).collect(),
    )
}

/// The lines that name a path under dist.
fn dist_lines(lines: &[String]) -> Vec<String> {
    lines
        .iter()
        .filter(|l| l.contains("dist/") || l.contains("dist'"))
        .cloned()
        .collect()
}

#[test]
fn a_dist_path_is_named_as_written_from_the_config_dir_and_absolute_from_elsewhere_in_every_config_mode()
 {
    assert!(tool_on_path("git"), "this test runs git");
    for mode in ["single crate", "lockstep", "per-crate"] {
        let repo = TempDir::new().unwrap();
        let extra = repo_in(mode, repo.path());
        let caller = TempDir::new().unwrap();
        let config = repo.path().join(".anodizer.yaml");
        let config = config.to_str().unwrap();
        // Every stage a snapshot runs on a host with cargo alone: signing and
        // the SBOM need cosign and syft, and a snapshot publishes nothing.
        let skip = "--skip=sign,sbom,publish,announce,verify-release";
        let mut snapshot = vec![
            "-f",
            config,
            "release",
            "--snapshot",
            "--single-target",
            skip,
            "--timeout",
            "5m",
        ];
        snapshot.extend(&extra);

        let (ok, inside) = anodizer(repo.path(), &snapshot);
        assert!(ok, "{mode}: {inside:#?}");
        let inside = dist_lines(&inside);
        assert!(
            inside.iter().any(|l| l == "• wrote ./dist/metadata.json"),
            "{mode}: started in the config's directory, the path prints as the config wrote it: {inside:#?}"
        );
        for stage_line in ["creating ./dist/", "combined checksums → ./dist/"] {
            assert!(
                inside.iter().any(|l| l.contains(stage_line)),
                "{mode}: the archive and checksum stages ran and named their dist path ({stage_line}): {inside:#?}"
            );
        }
        // The release refuses the dist the first run left.
        let (ok, refused_inside) = anodizer(repo.path(), &snapshot);
        assert!(!ok, "{mode}: {refused_inside:#?}");
        std::fs::remove_dir_all(repo.path().join("dist")).unwrap();

        let (ok, outside) = anodizer(caller.path(), &snapshot);
        assert!(ok, "{mode}: {outside:#?}");
        let (ok, refused_outside) = anodizer(caller.path(), &snapshot);
        assert!(!ok, "{mode}: {refused_outside:#?}");

        let root = repo.path().to_string_lossy().replace('\\', "/");
        let absolute = |lines: &[String]| -> Vec<String> {
            dist_lines(lines)
                .iter()
                .map(|l| l.replace("./dist", &format!("{root}/dist")))
                .collect()
        };
        assert_eq!(
            dist_lines(&outside),
            absolute(&inside),
            "{mode}: from another directory every dist path is the absolute one"
        );
        assert_eq!(
            dist_lines(&refused_outside),
            absolute(&refused_inside),
            "{mode}: the refusal names the dist the same way"
        );
        assert!(
            dist_lines(&refused_outside)
                .iter()
                .any(|l| l.contains(&format!("'{root}/dist'"))),
            "{mode}: {refused_outside:#?}"
        );
        // The page quotes the two spellings, the repository written as
        // /home/me/work/repo.
        let page = anodizer_core::test_helpers::docs_pages::read_docs_page(
            "getting-started/how-it-works.md",
        );
        let quoted: Vec<&str> = page
            .lines()
            .filter(|l| l.trim_start().starts_with("• wrote ") && l.contains("metadata.json"))
            .collect();
        let printed: Vec<String> = [&inside[..], &dist_lines(&outside)[..]]
            .concat()
            .into_iter()
            .filter(|l| l.contains("metadata.json"))
            // The Finalizing section's body column.
            .map(|l| format!("     {}", l.replace(&root, "/home/me/work/repo")))
            .collect();
        if mode == "single crate" {
            assert_eq!(
                quoted, printed,
                "how-it-works.md quotes what the runs print"
            );
        }
    }
}

#[test]
fn a_missing_release_notes_file_stops_every_run_shape_naming_the_path_as_typed_in_every_config_mode()
 {
    assert!(tool_on_path("git"), "this test runs git");
    for mode in ["single crate", "lockstep", "per-crate"] {
        let repo = TempDir::new().unwrap();
        let extra = repo_in(mode, repo.path());
        let caller = TempDir::new().unwrap();
        let config = repo.path().join(".anodizer.yaml");
        let config = config.to_str().unwrap();
        for shape in [&["--snapshot"][..], &["--dry-run"], &[]] {
            let mut args = vec![
                "-f",
                config,
                "release",
                "--release-notes",
                "missing/notes.md",
            ];
            args.extend(shape);
            args.extend(&extra);
            let (ok, lines) = anodizer(caller.path(), &args);
            assert!(!ok, "{mode} {shape:?}: {lines:#?}");
            assert!(
                lines
                    .iter()
                    .any(|l| l.contains("failed to read release notes file: missing/notes.md")),
                "{mode} {shape:?}: the missing file is named as typed: {lines:#?}"
            );
            assert!(
                !repo.path().join("dist").exists(),
                "{mode} {shape:?}: the run stopped before any stage"
            );
        }
    }
}

/// `-f other/../s1/.anodizer.yaml` enters `s1`: every dist path a run started
/// beside both directories prints names `s1`, never the `other/..` detour.
#[test]
fn a_config_named_through_a_detour_prints_its_paths_under_the_directory_it_names() {
    assert!(tool_on_path("git"), "this test runs git");
    let base = TempDir::new().unwrap();
    let base_path = anodizer_core::path_util::canonicalize(base.path()).unwrap();
    let repo = base_path.join("s1");
    std::fs::create_dir_all(base_path.join("other")).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    repo_in("single crate", &repo);
    let typed = format!(
        "other{0}..{0}s1{0}.anodizer.yaml",
        std::path::MAIN_SEPARATOR
    );
    let (ok, lines) = anodizer(
        &base_path,
        &[
            "-f",
            &typed,
            "release",
            "--snapshot",
            "--skip=build,archive,checksum,sign,sbom,publish,announce,verify-release,changelog",
        ],
    );
    assert!(ok, "{lines:#?}");
    let root = repo.to_string_lossy().replace('\\', "/");
    assert!(
        lines
            .iter()
            .any(|l| l == &format!("• wrote {root}/dist/metadata.json")),
        "{lines:#?}"
    );
    assert!(
        !lines.iter().any(|l| l.contains("other/..")),
        "no printed path keeps the detour: {lines:#?}"
    );
}

/// A `--release-notes` file that cannot be read stops the run even when
/// HEAD carries no release tag, where the run would otherwise end with
/// nothing to do.
#[test]
fn a_missing_release_notes_file_stops_a_run_with_no_tag_at_head_in_every_config_mode() {
    assert!(tool_on_path("git"), "this test runs git");
    for mode in ["single crate", "lockstep", "per-crate"] {
        let repo = TempDir::new().unwrap();
        repo_in(mode, repo.path());
        write(&repo.path().join("NOTES.txt"), "after the tag\n");
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "-q", "-m", "chore: after the tag"]);
        let config = repo.path().join(".anodizer.yaml");
        let (ok, lines) = anodizer(
            repo.path(),
            &[
                "-f",
                config.to_str().unwrap(),
                "release",
                "--dry-run",
                "--release-notes",
                "missing/notes.md",
            ],
        );
        assert!(!ok, "{mode}: {lines:#?}");
        assert!(
            lines
                .iter()
                .any(|l| l.contains("failed to read release notes file: missing/notes.md")),
            "{mode}: {lines:#?}"
        );
        assert!(
            !lines.iter().any(|l| l.contains("nothing to do")),
            "{mode}: the input is read before the no-op exit: {lines:#?}"
        );
    }
}

/// A dist the config writes as an absolute path prints that path whole,
/// whatever directory the run starts in: the config's own, `/`, or another
/// directory, in every config mode.
#[test]
fn an_absolute_dist_in_the_config_is_named_whole_from_every_directory_in_every_config_mode() {
    assert!(tool_on_path("git"), "this test runs git");
    for mode in ["single crate", "lockstep", "per-crate"] {
        let repo = TempDir::new().unwrap();
        let out_dir = TempDir::new().unwrap();
        let dist = out_dir.path().join("out");
        let dist_text = dist.to_string_lossy().replace('\\', "/");
        let extra = repo_with(mode, repo.path(), &format!("dist: '{dist_text}'\n"));
        let caller = TempDir::new().unwrap();
        let config = repo.path().join(".anodizer.yaml");
        let config = config.to_str().unwrap();
        let mut snapshot = vec![
            "-f",
            config,
            "release",
            "--snapshot",
            "--single-target",
            "--skip=sign,sbom,publish,announce,verify-release",
            "--timeout",
            "5m",
        ];
        snapshot.extend(&extra);
        let filesystem_root = std::path::PathBuf::from(if cfg!(windows) { "C:\\" } else { "/" });
        let mut seen: Vec<Vec<String>> = Vec::new();
        for cwd in [repo.path(), filesystem_root.as_path(), caller.path()] {
            let (ok, lines) = anodizer(cwd, &snapshot);
            assert!(ok, "{mode} from {}: {lines:#?}", cwd.display());
            let named: Vec<String> = lines
                .iter()
                .filter(|l| l.contains("/out/") || l.contains("/out'"))
                .cloned()
                .collect();
            assert!(
                named
                    .iter()
                    .any(|l| l == &format!("• wrote {dist_text}/metadata.json")),
                "{mode} from {}: {named:#?}",
                cwd.display()
            );
            assert!(
                named.iter().all(|l| l.contains(&dist_text)),
                "{mode} from {}: every out path is named whole: {named:#?}",
                cwd.display()
            );
            seen.push(named);
            std::fs::remove_dir_all(&dist).unwrap();
        }
        assert!(
            seen.windows(2).all(|w| w[0] == w[1]),
            "{mode}: the same lines from every directory: {seen:#?}"
        );
    }
}
