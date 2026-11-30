//! Integration test for `anodizer tag rollback`.
//!
//! Fixture: bare-bones repo with an initial commit + a "bump" commit
//! that creates a tag. Run `anodizer tag rollback --no-push` against
//! HEAD and assert:
//! - the tag at HEAD is gone,
//! - a revert commit replaces HEAD,
//! - the revert commit's subject carries the `chore(release): rollback`
//!   prefix and `[skip ci]` marker.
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

/// Build an `anodizer` command wired through [`sandbox_env`]. Returns the
/// command paired with the scratch [`TempDir`] guard the env points at; the
/// caller must hold the guard until after the command runs so the redirected
/// HOME / XDG dir is not reclaimed mid-spawn.
fn anodizer() -> (anodizer_core::test_helpers::network_guard::Offline, TempDir) {
    let mut cmd =
        anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"));
    let scratch = sandbox_env(&mut cmd);
    (cmd, scratch)
}

/// Redirect HOME / GIT_CONFIG_GLOBAL / GIT_CONFIG_SYSTEM at every git
/// child the test spawns so the host's global / system git config
/// (notably `commit.gpgsign = true`) cannot affect fixture-repo
/// behavior. Per-repo `git config user.email ...` writes already configure
/// the test repo, but `git commit` reads global settings on top of
/// that — without the redirection, a host with `commit.gpgsign`
/// globally enabled would try to sign with an unconfigured key and
/// the test would fail with a confusing "no secret key" error.
#[must_use = "hold the returned TempDir until after the command runs"]
fn sandbox_env(cmd: &mut Command) -> TempDir {
    // One scratch dir per spawn. Returned to the caller (rather than leaked)
    // so it is reclaimed at the end of the caller's scope, not the process —
    // it only needs to outlive the single command that reads HOME/XDG from it.
    let scratch = TempDir::new().expect("scratch tempdir for HOME redirect");
    sandbox_env_at(cmd, scratch.path());
    scratch
}

/// Apply the HOME/XDG/git-config redirection env onto `cmd` from a
/// caller-owned scratch `path`. Splitting the env-application from the
/// TempDir ownership lets a spawn-retry closure (which rebuilds the
/// `Command` on each attempt) reference a scratch dir hoisted into the
/// surrounding scope, so the dir outlives every `.output()` attempt.
fn sandbox_env_at(cmd: &mut Command, path: &Path) {
    cmd.env("HOME", path)
        .env("XDG_CONFIG_HOME", path)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null");
}

fn run_git(dir: &Path, args: &[&str]) {
    let scratch = TempDir::new().expect("scratch tempdir for HOME redirect");
    let out = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(dir).args(args);
            sandbox_env_at(&mut cmd, scratch.path());
            cmd.env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@test.com")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@test.com");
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

/// Identity-less init variant: skips the per-repo `user.email` /
/// `user.name` writes so the test mirrors a CI host where
/// `actions/checkout@v6` cloned the repo without committer identity
/// configured. The rollback path must fall back to the committer-env
/// injection so the revert commit is still created.
///
/// The setup commits still need *some* identity (the repo itself
/// has none) — those are provided per-spawn via env. The eventual
/// `anodizer tag rollback` invocation is what runs without inherited
/// `GIT_AUTHOR_*` / `GIT_COMMITTER_*` and exercises the fallback.
fn git_init_no_identity(dir: &Path) {
    run_git(dir, &["init", "-q", "-b", "master"]);
    // The fixture template writes an identity into every new repository;
    // this fixture is the host that has none.
    run_git(dir, &["config", "--unset", "user.email"]);
    run_git(dir, &["config", "--unset", "user.name"]);
}

/// Give the fixture a resolvable non-github.com origin: the
/// published-state guard's release probe is inapplicable there (warn +
/// proceed), so these offline `--no-push` / `--dry-run` tests exercise
/// their actual subject instead of the unresolvable-origin fail-closed
/// refusal. The URL is never contacted.
fn add_non_github_origin(dir: &Path) {
    run_git(
        dir,
        &["remote", "add", "origin", "https://gitlab.example/o/r.git"],
    );
}

fn git_tag_exists(dir: &Path, tag: &str) -> bool {
    let scratch = TempDir::new().expect("scratch tempdir for HOME redirect");
    let out = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(dir).args(["tag", "-l", tag]);
            sandbox_env_at(&mut cmd, scratch.path());
            cmd
        },
        "git",
    );
    !String::from_utf8_lossy(&out.stdout).trim().is_empty()
}

fn git_head_subject(dir: &Path) -> String {
    let scratch = TempDir::new().expect("scratch tempdir for HOME redirect");
    let out = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(dir)
                .args(["log", "-1", "--format=%s", "HEAD"]);
            sandbox_env_at(&mut cmd, scratch.path());
            cmd
        },
        "git",
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn git_head_sha(dir: &Path) -> String {
    let scratch = TempDir::new().expect("scratch tempdir for HOME redirect");
    let out = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(dir).args(["rev-parse", "HEAD"]);
            sandbox_env_at(&mut cmd, scratch.path());
            cmd
        },
        "git",
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[test]
fn tag_rollback_local_deletes_tag_and_creates_revert_commit() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    git_init(dir);

    fs::write(dir.join("README.md"), "init\n").unwrap();
    run_git(dir, &["add", "-A"]);
    run_git(dir, &["commit", "-q", "-m", "initial"]);

    // Simulate an anodizer-style bump commit + tag.
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"1.0.0\"\n",
    )
    .unwrap();
    run_git(dir, &["add", "-A"]);
    run_git(dir, &["commit", "-q", "-m", "chore(release): v1.0.0"]);
    run_git(dir, &["tag", "v1.0.0"]);
    add_non_github_origin(dir);

    assert!(
        git_tag_exists(dir, "v1.0.0"),
        "fixture setup: tag v1.0.0 should exist before rollback"
    );

    let (mut cmd, _scratch) = anodizer();
    let out = cmd
        .current_dir(dir)
        .args(["tag", "rollback", "--no-push"])
        .output()
        .expect("anodizer tag rollback should spawn");
    assert!(
        out.status.success(),
        "anodizer tag rollback exited with status {:?}\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );

    assert!(
        !git_tag_exists(dir, "v1.0.0"),
        "expected v1.0.0 to be deleted after rollback"
    );

    let subj = git_head_subject(dir);
    assert!(
        subj.starts_with("chore(release): rollback v1.0.0"),
        "unexpected HEAD subject after rollback: {subj}"
    );
    assert!(
        subj.contains("[skip ci]"),
        "rollback commit subject should contain [skip ci]: {subj}"
    );
}

#[test]
fn tag_rollback_dry_run_makes_no_mutations() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    git_init(dir);

    fs::write(dir.join("README.md"), "init\n").unwrap();
    run_git(dir, &["add", "-A"]);
    run_git(dir, &["commit", "-q", "-m", "initial"]);

    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"1.0.0\"\n",
    )
    .unwrap();
    run_git(dir, &["add", "-A"]);
    run_git(dir, &["commit", "-q", "-m", "chore(release): v1.0.0"]);
    run_git(dir, &["tag", "v1.0.0"]);
    add_non_github_origin(dir);
    let head_before = git_head_sha(dir);

    let (mut cmd, _scratch) = anodizer();
    let out = cmd
        .current_dir(dir)
        .args(["tag", "rollback", "--dry-run", "--no-push"])
        .output()
        .expect("anodizer tag rollback --dry-run should spawn");
    assert!(out.status.success(), "dry-run should succeed");

    assert!(
        git_tag_exists(dir, "v1.0.0"),
        "dry-run must not delete tags"
    );
    let head_after = git_head_sha(dir);
    assert_eq!(head_before, head_after, "dry-run must not move HEAD");
}

/// B-R1: simulate a bare-CI host. The repo's git config has neither
/// `user.email` nor `user.name`, and the anodizer subprocess is
/// spawned without inherited `GIT_AUTHOR_*` / `GIT_COMMITTER_*` env.
/// `anodizer tag rollback` must still create the revert commit by
/// injecting a synthetic identity for the spawn — without that
/// fallback the CI rollback step would die with "Author identity
/// unknown".
#[test]
fn tag_rollback_works_on_identity_less_host() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    git_init_no_identity(dir);

    fs::write(dir.join("README.md"), "init\n").unwrap();
    run_git(dir, &["add", "-A"]);
    run_git(dir, &["commit", "-q", "-m", "initial"]);
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"1.0.0\"\n",
    )
    .unwrap();
    run_git(dir, &["add", "-A"]);
    run_git(dir, &["commit", "-q", "-m", "chore(release): v1.0.0"]);
    run_git(dir, &["tag", "v1.0.0"]);
    add_non_github_origin(dir);

    // Spawn anodizer WITHOUT inheriting committer env. Manually
    // construct the command (the `anodizer()` helper would inherit
    // committer env if the test process had it, so it is cleared
    // explicitly here and the fallback path is exercised).
    let mut cmd =
        anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"));
    cmd.current_dir(dir)
        .args(["tag", "rollback", "--no-push"])
        .env_remove("GIT_AUTHOR_NAME")
        .env_remove("GIT_AUTHOR_EMAIL")
        .env_remove("GIT_COMMITTER_NAME")
        .env_remove("GIT_COMMITTER_EMAIL");
    let _scratch = sandbox_env(&mut cmd);
    let out = cmd
        .output()
        .expect("anodizer tag rollback should spawn on identity-less host");
    assert!(
        out.status.success(),
        "rollback must succeed without configured/inherited committer identity; \
         stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    assert!(
        !git_tag_exists(dir, "v1.0.0"),
        "expected v1.0.0 to be deleted on identity-less rollback"
    );
    let subj = git_head_subject(dir);
    assert!(
        subj.starts_with("chore(release): rollback v1.0.0"),
        "revert must land even when user.email/name are unset: {subj}"
    );

    // Repo's LOCAL config must remain identity-less — the fix is
    // env-only, never `git config user.email ...`. (Use `--local` so
    // the host's global `~/.gitconfig` doesn't leak into the check.)
    let cfg_scratch = TempDir::new().expect("scratch tempdir for HOME redirect");
    let cfg = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cfg_cmd = Command::new("git");
            cfg_cmd
                .current_dir(dir)
                .args(["config", "--local", "--get", "user.email"]);
            sandbox_env_at(&mut cfg_cmd, cfg_scratch.path());
            cfg_cmd
        },
        "git",
    );
    assert!(
        !cfg.status.success() || cfg.stdout.is_empty(),
        "rollback must not write user.email into repo's local config; got: {}",
        String::from_utf8_lossy(&cfg.stdout)
    );
}

/// The partial-rollback transcript on release-resilience.md is what
/// `anodizer tag rollback` prints: a per-crate workspace whose release run
/// cut `app-v2.0.0` and `core-v1.0.0`, with only `core-v1.0.0` at HEAD.
/// core's blob, artifactory and uploads rows are rolled back against a
/// loopback store and server, app's rows and tag stay, the run exits 0 and
/// every `•` line of the quoted block is a line the binary printed, in
/// order.
#[test]
fn the_partial_rollback_transcript_quoted_in_the_resilience_docs_is_what_the_binary_prints() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use anodizer_core::publish_evidence::{
        ArtifactoryExtra, ArtifactoryTargetSnapshot, BlobExtra, BlobTargetSnapshot,
    };
    use anodizer_core::publish_report::{PublishReport, PublisherOutcome, PublisherResult};
    use anodizer_core::test_helpers::scripted_responder::{
        ScriptedRoute, spawn_scripted_responder_with,
    };
    use anodizer_core::{PublishEvidence, PublishEvidenceExtra, PublisherGroup};
    use anodizer_stage_publish::run_summary::{RunSummary, RunSummaryResult, write_summary_json};

    const KEYS: [&str; 3] = [
        "releases/core-v1.0.0/core.tar.gz",
        "releases/core-v1.0.0/core.zip",
        "releases/core-v1.0.0/checksums.txt",
    ];
    const DELETED: &str = "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n";
    let delete_result: &'static str = Box::leak(
        {
            let body = format!(
                "<DeleteResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">{}</DeleteResult>",
                KEYS.iter()
                    .map(|k| format!("<Deleted><Key>{k}</Key></Deleted>"))
                    .collect::<String>()
            );
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
        }
        .into_boxed_str(),
    );
    let (addr, requests) = spawn_scripted_responder_with(move |_| {
        let mut routes = vec![ScriptedRoute {
            method: "POST",
            path_pattern: "/my-release-bucket?delete",
            response: delete_result,
            times: None,
        }];
        for path in [
            "/artifactory/core-1.0.0.tar.gz",
            "/artifactory/core-1.0.0.zip",
            "/uploads/core-1.0.0.tar.gz",
            "/uploads/core-1.0.0.zip",
        ] {
            routes.push(ScriptedRoute {
                method: "DELETE",
                path_pattern: path,
                response: DELETED,
                times: None,
            });
        }
        routes
    });

    let tmp = TempDir::new().unwrap();
    // The binary prints paths under the cwd it reads back, which macOS
    // resolves through `/private`; dunce keeps a Windows path free of `\\?\`.
    let dir = &dunce::canonicalize(tmp.path()).unwrap();
    git_init(dir);
    let mut yaml = String::from("project_name: demo\ncrates:\n");
    for (name, version) in [("core", "1.0.0"), ("app", "2.0.0")] {
        fs::create_dir_all(dir.join(format!("crates/{name}/src"))).unwrap();
        fs::write(
            dir.join(format!("crates/{name}/src/main.rs")),
            "fn main() {}\n",
        )
        .unwrap();
        fs::write(
            dir.join(format!("crates/{name}/Cargo.toml")),
            format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2021\"\n"),
        )
        .unwrap();
        yaml.push_str(&format!(
            "  - name: {name}\n    path: crates/{name}\n    tag_template: \"{name}-v{{{{ .Version }}}}\"\n    blobs:\n      - provider: s3\n        bucket: my-release-bucket\n"
        ));
    }
    yaml.push_str(&format!(
        "artifactories:\n  - name: production\n    target: \"http://{addr}/artifactory/\"\nuploads:\n  - name: production\n    target: \"http://{addr}/uploads/\"\n"
    ));
    fs::write(dir.join(".anodizer.yaml"), yaml).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/core\", \"crates/app\"]\n",
    )
    .unwrap();
    fs::write(dir.join(".gitignore"), "target\ndist\n").unwrap();
    run_git(dir, &["add", "-A"]);
    run_git(dir, &["commit", "-q", "-m", "initial"]);
    run_git(dir, &["tag", "app-v2.0.0"]);
    fs::write(dir.join("README.md"), "core 1.0.0\n").unwrap();
    run_git(dir, &["add", "-A"]);
    run_git(
        dir,
        &["commit", "-q", "-m", "chore(release): bump core to 1.0.0"],
    );
    run_git(dir, &["tag", "core-v1.0.0"]);
    add_non_github_origin(dir);

    let blob = |crate_name: &str| {
        let mut evidence = PublishEvidence::new("blob");
        evidence.extra = PublishEvidenceExtra::Blob(BlobExtra {
            blob_targets: KEYS
                .iter()
                .map(|key| BlobTargetSnapshot {
                    provider: "s3".to_string(),
                    bucket: "my-release-bucket".to_string(),
                    key: key.replace("core", crate_name),
                    region: Some("us-east-1".to_string()),
                    endpoint: Some(format!("http://{addr}")),
                    endpoint_carries_secret: false,
                    overwrote: false,
                })
                .collect(),
        });
        evidence
    };
    let http = |publisher: &str, crate_name: &str| {
        let urls: Vec<String> = ["tar.gz", "zip"]
            .iter()
            .map(|ext| format!("http://{addr}/{publisher}/{crate_name}-1.0.0.{ext}"))
            .collect();
        let mut evidence = PublishEvidence::new(publisher);
        evidence.artifact_paths = urls.iter().map(std::path::PathBuf::from).collect();
        evidence.extra = PublishEvidenceExtra::Artifactory(ArtifactoryExtra {
            artifactory_targets: urls
                .iter()
                .map(|url| ArtifactoryTargetSnapshot {
                    entry: "production".to_string(),
                    url: url.clone(),
                    url_carries_secret: false,
                    auth_used: Some(false),
                    ..Default::default()
                })
                .collect(),
        });
        evidence
    };
    let rows: Vec<PublisherResult> = ["app", "core"]
        .into_iter()
        .flat_map(|c| {
            [blob(c), http("artifactory", c), http("uploads", c)]
                .into_iter()
                .map(move |evidence| PublisherResult {
                    name: evidence.publisher.clone(),
                    group: PublisherGroup::Assets,
                    required: false,
                    outcome: PublisherOutcome::Succeeded,
                    evidence: Some(evidence),
                    entry_skips: Vec::new(),
                    entry_owners: Default::default(),
                    crate_name: Some(c.to_string()),
                })
        })
        .collect();
    let run_dir = dir.join("dist/run-core-v1.0.0");
    fs::create_dir_all(&run_dir).unwrap();
    let report = PublishReport {
        results: rows.clone(),
        ..Default::default()
    };
    fs::write(
        run_dir.join("report.json"),
        serde_json::to_string_pretty(&report).unwrap(),
    )
    .unwrap();
    let summary = RunSummary {
        schema_version: RunSummary::CURRENT_SCHEMA_VERSION,
        anodizer_version: "0.0.0-test".to_string(),
        tag: "core-v1.0.0".to_string(),
        tags: vec!["app-v2.0.0".to_string(), "core-v1.0.0".to_string()],
        submitter_gated: false,
        announce_gated: false,
        publishers_succeeded: rows.len() as u32,
        publishers_failed: 0,
        irreversibly_published: false,
        verify_release: None,
        retry_backoff_secs: 0.0,
        retry_by_scope: vec![],
        results: rows
            .iter()
            .map(|r| RunSummaryResult {
                name: r.name.clone(),
                group: r.group,
                required: r.required,
                status: "succeeded".to_string(),
                evidence: r.evidence.clone(),
                entry_skips: Vec::new(),
                entry_owners: Default::default(),
                crate_name: r.crate_name.clone(),
            })
            .collect(),
        determinism_allowlist: Default::default(),
    };
    write_summary_json(&summary, &run_dir.join("summary.json")).unwrap();

    let (mut cmd, _scratch) = anodizer();
    let out = cmd
        .current_dir(dir)
        .args(["tag", "rollback", "--no-push"])
        .env("AWS_SKIP_SIGNATURE", "true")
        .env_remove("AWS_ENDPOINT")
        .env_remove("AWS_ENDPOINT_URL")
        .output()
        .expect("anodizer tag rollback should spawn");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success(),
        "exit {:?}:\n{text}",
        out.status.code()
    );
    let shown_dir = dir.display().to_string();
    let printed: Vec<String> = text
        .lines()
        .filter_map(|l| l.trim_start().strip_prefix("• "))
        .map(|m| m.replace(&shown_dir, "/src/proj").replace('\\', "/"))
        .collect();
    let page =
        anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/release-resilience.md");
    let (_, after) = page
        .split_once("$ anodizer tag rollback --no-push          # only core-v1.0.0 at HEAD\n")
        .expect("the page quotes the partial rollback");
    let quoted: Vec<String> = after
        .lines()
        .take_while(|l| !l.starts_with("```"))
        .filter_map(|l| l.trim_start().strip_prefix("• "))
        .map(str::to_string)
        .collect();
    assert_eq!(quoted.len(), 14, "{quoted:#?}");
    assert!(
        printed
            .windows(quoted.len())
            .any(|w| w == quoted.as_slice()),
        "the quoted lines are not printed in order:\nquoted: {quoted:#?}\nprinted: {printed:#?}"
    );
    assert!(
        !git_tag_exists(dir, "core-v1.0.0"),
        "core's tag is rolled back"
    );
    assert!(git_tag_exists(dir, "app-v2.0.0"), "app's tag stays");
    let rollback: PublishReport =
        serde_json::from_str(&fs::read_to_string(run_dir.join("rollback.json")).unwrap()).unwrap();
    let touched: Vec<(String, Option<String>, bool)> = rollback
        .results
        .iter()
        .map(|r| {
            (
                r.name.clone(),
                r.crate_name.clone(),
                r.outcome != PublisherOutcome::Succeeded,
            )
        })
        .collect();
    for (name, crate_name, changed) in &touched {
        assert_eq!(
            *changed,
            crate_name.as_deref() == Some("core"),
            "{name} of {crate_name:?}: {touched:?}"
        );
    }
    let seen = requests.lock().unwrap();
    assert!(
        seen.iter().all(|r| !r.path.contains("app")),
        "no request touches app's work: {seen:?}"
    );
}

/// An optional-deps npm entry publishes each per-platform package before its
/// metapackage, so a run that stopped between them burned the platform
/// version alone. `tag rollback` asks the registry about every package the
/// entry publishes: here the platform package is live and the metapackage is
/// not, and the rollback refuses naming the platform package, unpublishes
/// nothing and keeps the tag.
#[test]
fn a_live_platform_package_beside_an_absent_metapackage_refuses_the_rollback() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use anodizer_core::test_helpers::scripted_responder::{
        ScriptedRoute, spawn_scripted_responder,
    };
    let (addr, requests) = spawn_scripted_responder(vec![ScriptedRoute {
        method: "GET",
        path_pattern: "/npm/@o%2Fdemo-cli-linux-x64-glibc/1.0.0",
        response: "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}",
        times: None,
    }]);

    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    git_init(dir);
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"1.0.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        dir.join(".anodizer.yaml"),
        format!(
            "project_name: demo\ncrates:\n  - name: demo\n    path: .\n    tag_template: \"v{{{{ .Version }}}}\"\n    builds:\n      - targets: [x86_64-unknown-linux-gnu, x86_64-apple-darwin]\nnpms:\n  - name: demo-cli\n    scope: \"@o\"\n    registry: \"http://{addr}/npm/\"\n    targets: [x86_64-unknown-linux-gnu]\n"
        ),
    )
    .unwrap();
    fs::write(dir.join(".gitignore"), "target\ndist\n").unwrap();
    run_git(dir, &["add", "-A"]);
    run_git(
        dir,
        &["commit", "-q", "-m", "chore(release): bump to 1.0.0"],
    );
    run_git(dir, &["tag", "v1.0.0"]);
    add_non_github_origin(dir);

    let (mut cmd, _scratch) = anodizer();
    let out = cmd
        .current_dir(dir)
        .args(["tag", "rollback", "--no-push"])
        .output()
        .expect("anodizer tag rollback should spawn");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!out.status.success(), "the rollback must refuse:\n{text}");
    assert!(
        text.contains("v1.0.0: npm '@o/demo-cli-linux-x64-glibc@1.0.0' on http://"),
        "the refusal names the live platform package:\n{text}"
    );
    assert!(
        !text.contains("carries no npm one-way door"),
        "no line may call the tag clear:\n{text}"
    );
    assert!(git_tag_exists(dir, "v1.0.0"), "the tag is kept");
    let seen: Vec<String> = requests
        .lock()
        .unwrap()
        .iter()
        .map(|r| format!("{} {}", r.method, r.path))
        .collect();
    assert!(
        seen.contains(&"GET /npm/demo-cli/1.0.0".to_string()),
        "the metapackage is asked about too: {seen:?}"
    );
    assert!(
        seen.iter().all(|r| r.starts_with("GET ")),
        "nothing is unpublished: {seen:?}"
    );
}
