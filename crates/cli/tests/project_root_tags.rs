//! A release run with `-f <repo>/.anodizer.yaml` reads its tags, its version
//! and its changelog from the repository holding that config, whatever
//! directory it is started in.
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
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anodizer"));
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

    // The runs started elsewhere go first: each writes its `config.yaml`
    // into the dist of the directory it was started in, and the run in the
    // repository would leave the repository dirty for the others.
    let foreign: Vec<(&str, Vec<String>)> = [
        ("a directory outside any repository", plain.path()),
        ("another repository", other.path()),
    ]
    .into_iter()
    .map(|(shape, cwd)| {
        let (ok, lines) = dry_run(cwd, Some(&config));
        assert!(ok, "from {shape}: {lines:#?}");
        (shape, lines)
    })
    .collect();

    let (ok, inside) = dry_run(repo.path(), None);
    assert!(ok, "{inside:#?}");
    assert!(
        inside
            .iter()
            .any(|line| line.contains("crate 'app': range app-v1.0.0..HEAD (family 'app-v*')")),
        "the run in the repository reads its own tags: {inside:#?}"
    );
    for (shape, lines) in foreign {
        assert_eq!(lines, inside, "from {shape}");
    }
}
