//! A run with `-f <repo>/.anodizer.yaml` reads its tags, its version, its
//! changelog and its sources from the repository holding that config, and
//! writes its dist there, whatever directory it is started in.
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

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// Two crates tagged separately: `app-v1.0.0` and `core-v1.0.0` on the first
/// commit, `app-v2.0.0` on HEAD after one `feat(app)` commit.
fn tagged_repo(dir: &Path) {
    write(
        &dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\", \"core\"]\nresolver = \"2\"\n",
    );
    for name in ["app", "core"] {
        write(
            &dir.join(name).join("Cargo.toml"),
            &format!("[package]\nname = \"{name}\"\nversion = \"2.0.0\"\nedition = \"2021\"\n"),
        );
        write(&dir.join(name).join("src/main.rs"), "fn main() {}\n");
    }
    write(
        &dir.join(".anodizer.yaml"),
        "crates:\n  - name: app\n    path: app\n    tag_template: \"app-v{{ .Version }}\"\n  - name: core\n    path: core\n    tag_template: \"core-v{{ .Version }}\"\n",
    );
    write(&dir.join(".gitignore"), "dist/\n");
    git(dir, &["init", "-q", "-b", "master"]);
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "feat: first"]);
    git(dir, &["tag", "app-v1.0.0"]);
    git(dir, &["tag", "core-v1.0.0"]);
    write(&dir.join("app/NOTE"), "x\n");
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "feat(app): second app change"]);
    git(dir, &["tag", "app-v2.0.0"]);
}

/// A repository of its own, holding a decoy `app-v7.0.0` and a `v9.9.9`.
fn other_repo(dir: &Path) {
    write(
        &dir.join("Cargo.toml"),
        "[package]\nname = \"other\"\nversion = \"9.9.9\"\nedition = \"2021\"\n",
    );
    write(&dir.join("src/main.rs"), "fn main() {}\n");
    write(
        &dir.join(".anodizer.yaml"),
        "crates:\n  - name: other\n    path: .\n    tag_template: \"v{{ .Version }}\"\n",
    );
    git(dir, &["init", "-q", "-b", "master"]);
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "feat: other"]);
    git(dir, &["tag", "v9.9.9"]);
    git(dir, &["tag", "app-v7.0.0"]);
}

/// `release --dry-run --crate app` at `--verbose`, started in `cwd`, with
/// `-f` naming `config` when given: whether it succeeded and its lines, each
/// `\\` read as `/`.
fn dry_run(cwd: &Path, config: Option<&Path>) -> (bool, Vec<String>) {
    let mut cmd =
        anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"));
    cmd.arg("--verbose");
    if let Some(config) = config {
        cmd.arg("-f").arg(config);
    }
    let out = cmd
        .args([
            "release",
            "--dry-run",
            "--crate",
            "app",
            "--skip=build,archive,checksum,sign,sbom,publish,announce,verify-release",
        ])
        .current_dir(cwd)
        .env("NO_COLOR", "1")
        .env_remove("GITHUB_TOKEN")
        .env_remove("GITHUB_ACTIONS")
        .env_remove("GITHUB_REF_NAME")
        .env_remove("ANODIZER_CURRENT_TAG")
        .env_remove("CI")
        // An inherited target directory sends cargo's output outside the
        // repository the config names; the build is read from that repository.
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET_DIR")
        .output()
        .unwrap();
    let printed = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let lines = printed
        .lines()
        .map(|line| line.trim_end().replace('\\', "/"))
        .collect();
    (out.status.success(), lines)
}

#[test]
fn a_release_named_by_its_config_reads_the_tags_of_that_repository_from_any_cwd() {
    assert!(tool_on_path("git"), "this test runs git");
    let repo = TempDir::new().unwrap();
    tagged_repo(repo.path());
    let other = TempDir::new().unwrap();
    other_repo(other.path());
    let plain = TempDir::new().unwrap();
    let config = repo.path().join(".anodizer.yaml");

    // Every run writes its `config.yaml` into the repository's dist, and the
    // next run reports it as stale; dist is cleared before each run so all
    // of them meet the repository as a fresh clone would.
    let foreign: Vec<(&str, Vec<String>)> = [
        ("a directory outside any repository", plain.path()),
        ("another repository", other.path()),
    ]
    .into_iter()
    .map(|(shape, cwd)| {
        std::fs::remove_dir_all(repo.path().join("dist")).ok();
        let (ok, lines) = dry_run(cwd, Some(&config));
        assert!(ok, "from {shape}: {lines:#?}");
        (shape, lines)
    })
    .collect();

    std::fs::remove_dir_all(repo.path().join("dist")).ok();
    let (ok, inside) = dry_run(repo.path(), None);
    assert!(ok, "{inside:#?}");
    assert!(
        inside
            .iter()
            .any(|line| line.contains("crate 'app': range app-v1.0.0..HEAD (family 'app-v*')")),
        "the run in the repository reads its own tags: {inside:#?}"
    );
    // A run moved into the repository by `-f` names a dist path by its
    // absolute form, which the run started there names as the config wrote it.
    let root = repo.path().to_string_lossy().replace('\\', "/");
    let expected: Vec<String> = inside
        .iter()
        .map(|l| l.replace("./dist", &format!("{root}/dist")))
        .collect();
    for (shape, lines) in foreign {
        assert_eq!(lines, expected, "from {shape}");
    }
}

/// `anodizer <args>` started in `cwd`: whether it succeeded, its stdout and
/// its stderr, each `\\` read as `/`.
fn anodizer(cwd: &Path, args: &[&str]) -> (bool, String, String) {
    let out = anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
        .args(args)
        .current_dir(cwd)
        .env("NO_COLOR", "1")
        .env_remove("GITHUB_TOKEN")
        .env_remove("GITHUB_ACTIONS")
        .env_remove("GITHUB_REF_NAME")
        .env_remove("ANODIZER_CURRENT_TAG")
        .env_remove("CI")
        // An inherited target directory sends cargo's output outside the
        // repository the config names; the build is read from that repository.
        .env_remove("CARGO_TARGET_DIR")
        .env_remove("CARGO_BUILD_TARGET_DIR")
        .output()
        .unwrap();
    let text = |b: &[u8]| String::from_utf8_lossy(b).replace('\\', "/");
    (out.status.success(), text(&out.stdout), text(&out.stderr))
}

#[test]
fn a_changelog_named_by_its_config_prints_the_same_notes_from_any_cwd() {
    assert!(tool_on_path("git"), "this test runs git");
    let repo = TempDir::new().unwrap();
    tagged_repo(repo.path());
    let other = TempDir::new().unwrap();
    other_repo(other.path());
    let plain = TempDir::new().unwrap();
    let config = repo.path().join(".anodizer.yaml");
    let config = config.to_str().unwrap();
    let args = [
        "-f",
        config,
        "changelog",
        "app-v2.0.0",
        "--format",
        "release-notes",
    ];

    let (ok, inside, err) = anodizer(repo.path(), &args);
    assert!(ok, "{err}");
    assert!(inside.contains("second app change"), "{inside}");
    for (shape, cwd) in [
        ("a directory outside any repository", plain.path()),
        ("another repository", other.path()),
    ] {
        let (ok, notes, err) = anodizer(cwd, &args);
        assert!(ok, "from {shape}: {err}");
        assert_eq!(notes, inside, "from {shape}");
    }
}

#[test]
fn a_snapshot_named_by_its_config_builds_and_describes_that_repository_from_another_one() {
    assert!(tool_on_path("git"), "this test runs git");
    let repo = TempDir::new().unwrap();
    bootstrap_minimal_cargo_repo(repo.path(), "rooted");
    write(
        &repo.path().join("src/main.rs"),
        "fn main() { println!(\"alpha\"); }\n",
    );
    let host = host_triple();
    write(
        &repo.path().join(".anodizer.yaml"),
        &format!(
            "crates:\n  - name: rooted\n    path: .\n    builds:\n      - binary: rooted\n        targets: [{host}]\n    archives:\n      - name_template: \"rooted-archive\"\n        formats: [tar.gz]\nsboms:\n  - artifacts: archive\n    documents: [\"{{{{ .ArtifactName }}}}.cdx.json\"]\n"
        ),
    );
    git(repo.path(), &["add", "-A"]);
    git(
        repo.path(),
        &["commit", "-q", "-m", "chore: release config"],
    );
    let other = TempDir::new().unwrap();
    other_repo(other.path());
    write(
        &other.path().join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"decoy-package\"\nversion = \"9.9.9\"\n",
    );
    let config = repo.path().join(".anodizer.yaml");

    let (ok, out, err) = anodizer(
        other.path(),
        &[
            "-f",
            config.to_str().unwrap(),
            "release",
            "--snapshot",
            "--skip=release,publish,docker,sign,announce,changelog,nfpm",
            "--timeout",
            "5m",
        ],
    );
    assert!(ok, "{out}{err}");
    assert!(
        !other.path().join("dist").exists(),
        "the other repository gets no dist"
    );
    let dist = repo.path().join("dist");
    let files = walk_files(&dist);
    let names: Vec<&str> = files.iter().map(|(rel, _)| rel.as_str()).collect();
    assert!(names.contains(&"rooted-archive.tar.gz"), "{names:#?}");
    // The built binary is the config's crate: a build of the other repository
    // prints nothing.
    let artifacts: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(dist.join("artifacts.json")).expect("dist/artifacts.json"),
    )
    .expect("artifacts.json is JSON");
    let binary = artifacts
        .as_array()
        .into_iter()
        .flatten()
        .find(|a| a["kind"] == "binary")
        .and_then(|a| a["path"].as_str())
        .map(|p| repo.path().join(p))
        .unwrap_or_else(|| panic!("a binary in {artifacts:#}"));
    let ran = Command::new(&binary).output().unwrap();
    assert!(ran.status.success(), "{ran:?}");
    assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), "alpha");
    assert!(
        repo.path().join("target").is_dir() && !other.path().join("target").exists(),
        "cargo built the config's crate in its own repository"
    );
    let (_, sbom) = files
        .iter()
        .find(|(rel, _)| rel.ends_with(".cdx.json"))
        .unwrap_or_else(|| panic!("an SBOM in {names:#?}"));
    let sbom = std::fs::read_to_string(sbom).unwrap();
    assert!(sbom.contains("\"rooted\""), "{sbom}");
    assert!(
        !sbom.contains("decoy-package"),
        "the SBOM read the other repository's Cargo.lock: {sbom}"
    );
}

/// A lockstep workspace whose `[workspace.package].version` sits above the
/// config's directory: `tag` refuses the crate before it writes a tag, the
/// release at the tag the shared version carries builds that version, and
/// the release at any other tag is refused, both reading the version the
/// workspace root holds.
#[test]
fn a_config_below_its_cargo_workspace_is_refused_alike_by_tag_and_release() {
    assert!(tool_on_path("git"), "this test runs git");
    let root = TempDir::new().unwrap();
    let dir = root.path();
    write(
        &dir.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nresolver = \"2\"\n\n[workspace.package]\nversion = \"1.2.0\"\n",
    );
    write(
        &dir.join("app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion.workspace = true\nedition = \"2021\"\n",
    );
    write(&dir.join("app/src/main.rs"), "fn main() {}\n");
    let host = host_triple();
    write(
        &dir.join("app/.anodizer.yaml"),
        &format!(
            "crates:\n  - name: app\n    path: .\n    tag_template: \"v{{{{ .Version }}}}\"\n    builds:\n      - binary: app\n        targets: [{host}]\n"
        ),
    );
    git(dir, &["init", "-q", "-b", "master"]);
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "feat: first"]);
    git(dir, &["tag", "v1.2.0"]);
    write(&dir.join("app/NOTE"), "x\n");
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "fix: second"]);
    let config = dir.join("app/.anodizer.yaml");
    let config = config.to_str().unwrap();
    // A `-f` run started outside the config's directory names both
    // manifests whole; the workspace root is the one cargo resolved.
    let shown = anodizer_core::path_util::canonicalize(dir).unwrap();
    let reason = format!(
        "{}/app/Cargo.toml takes its version from [workspace.package].version (1.2.0) \
         in {}/Cargo.toml through `version.workspace = true`",
        dir.display(),
        shown.display()
    )
    // The run's output is read with `/` for every separator.
    .replace('\\', "/");

    let (ok, out, err) = anodizer(dir, &["-f", config, "tag", "--dry-run"]);
    assert!(!ok, "{out}{err}");
    assert!(err.contains("cannot tag crate 'app': "), "{err}");
    assert!(err.contains(&reason), "{err}");

    // At the tag the shared version carries, the release builds that version.
    let (ok, out, err) = anodizer(
        dir,
        &[
            "-f",
            config,
            "release",
            "--snapshot",
            "--skip=release,publish,announce",
        ],
    );
    assert!(ok, "{out}{err}");
    assert!(
        format!("{out}{err}").contains("app_1.2.0-SNAPSHOT"),
        "{out}{err}"
    );

    // A tag the shared version does not carry is refused, naming the version
    // the workspace root holds.
    // The snapshot's dist is cleared so the refusal is the run's first error.
    std::fs::remove_dir_all(Path::new(config).parent().unwrap().join("dist")).unwrap();
    git(dir, &["tag", "v1.3.0"]);
    let (ok, out, err) = anodizer(
        dir,
        &[
            "-f",
            config,
            "release",
            "--dry-run",
            "--skip=release,publish,announce",
        ],
    );
    assert!(!ok, "{out}{err}");
    assert!(
        err.contains(
            "cannot release crate 'app' at 1.3.0 from tag v1.3.0: tag v1.3.0 does not carry \
             [workspace.package].version 1.2.0"
        ),
        "{out}{err}"
    );
    let tags = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.args(["tag", "--list"]).current_dir(dir);
            cmd
        },
        "git",
    );
    assert_eq!(
        String::from_utf8_lossy(&tags.stdout).trim(),
        "v1.2.0\nv1.3.0"
    );
}

#[test]
fn a_path_flag_is_read_from_where_the_command_was_typed_and_printed_as_typed() {
    assert!(tool_on_path("git"), "this test runs git");
    let repo = TempDir::new().unwrap();
    tagged_repo(repo.path());
    let caller = TempDir::new().unwrap();
    write(&caller.path().join("notes.md"), "notes from the caller\n");
    write(&caller.path().join("hdr.md"), "header from the caller\n");
    let config = repo.path().join(".anodizer.yaml");
    let config = config.to_str().unwrap();
    let skip = "--skip=build,archive,checksum,sign,sbom,publish,announce,verify-release";
    let base = ["-f", config, "release", "--dry-run", "--crate", "app", skip];

    let mut args = base.to_vec();
    args.extend([
        "--release-notes",
        "notes.md",
        "--release-header",
        "hdr.md",
        "--summary-json",
        "out/summary.json",
    ]);
    let (ok, out, err) = anodizer(caller.path(), &args);
    assert!(ok, "{out}{err}");
    assert!(
        format!("{out}{err}").contains("using custom release notes from notes.md"),
        "the notes are read beside the caller and named as typed: {out}{err}"
    );
    assert!(
        !repo.path().join("out").exists(),
        "a flag's path is never read against the config's directory"
    );

    let mut args = base.to_vec();
    args.extend(["--release-header", "missing.md"]);
    let (ok, out, err) = anodizer(caller.path(), &args);
    assert!(!ok, "{out}{err}");
    assert!(
        err.contains("failed to read release header file: missing.md"),
        "the missing path is named as typed: {err}"
    );
}
