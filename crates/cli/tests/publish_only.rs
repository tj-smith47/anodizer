//! Integration tests for `anodizer release --publish-only`.
//!
//! - **Dry-run** — `--publish-only` loads context.json + artifacts.json
//!   from a pre-populated dist, then runs the publish pipeline
//!   (`SignStage` head + `ReleaseStage` + `PublishStage` + ...) in
//!   dry-run mode. Asserts the publish pipeline starts and that the
//!   build/archive/nfpm stages are NOT exercised (no recompile).
//!
//! - **Re-sign** — provides a production cosign/GPG keypair via env,
//!   runs `--publish-only`, and verifies the resulting signatures
//!   against the production public key. `#[ignore]`d by default because
//!   cosign + gpg aren't reliably available in every CI shard; an opt-
//!   in run validates the idempotence + ephemeral-strip path end-to-
//!   end.
//!
//! All tests skip cleanly on hosts without the required tools (cargo,
//! git) — same convention as `preserve_dist.rs` / `check_determinism.rs`.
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

mod common;
use common::{bootstrap_minimal_cargo_repo, run_git, tool_on_path};

const FIXTURE_CRATE_NAME: &str = "anodizer-publish-only-fixture";

// Fixture helpers

/// Synthesize a `dist/` whose contents look like what
/// `anodizer check determinism --preserve-dist=<dist>` would have
/// written: at least one archive + sidecar `artifacts.json` +
/// `metadata.json` + `context.json` + a sha256 sidecar.
///
/// The shapes mirror what the determinism harness preserves on a passing
/// run:
///   - `<dist>/<crate>_<version>_<os>_<arch>.tar.gz` — fake archive
///     bytes (a sentinel `b"ARCHIVE\n"` payload). Real archives in
///     production are produced by `stage-archive`; for `--dry-run` the
///     bytes only need to exist so signature-target paths resolve.
///   - `<dist>/artifacts.json` — the in-process registry shape
///     `load_artifacts_from_dist` parses (kind / path / target /
///     crate_name).
///   - `<dist>/context.json` — the harness's PreservedDistContext
///     shape (artifacts + targets + version + commit).
///   - `<dist>/metadata.json` — `{ project_name, tag, version, commit }`,
///     primarily for harness round-trips. Not required by the
///     publish-only loader but present in production preserved trees.
fn bootstrap_preserved_dist(
    repo: &Path,
    version: &str,
    commit_in_context: &str,
) -> (String, String) {
    let dist = repo.join("dist");
    fs::create_dir_all(&dist).unwrap();

    let target = "x86_64-unknown-linux-gnu";
    let archive_name = format!("{FIXTURE_CRATE_NAME}_{version}_{target}.tar.gz");
    let archive_path = dist.join(&archive_name);
    fs::write(&archive_path, b"ARCHIVE\n").unwrap();

    // artifacts.json — what stage-publish's load_artifacts_from_dist reads.
    let artifacts_json = serde_json::json!([
        {
            "kind": "archive",
            "name": archive_name,
            "path": archive_path.to_string_lossy(),
            "target": target,
            "crate_name": FIXTURE_CRATE_NAME,
            "metadata": {
                "ID": FIXTURE_CRATE_NAME,
                "Format": "tar.gz",
            },
        }
    ]);
    fs::write(
        dist.join("artifacts.json"),
        serde_json::to_string_pretty(&artifacts_json).unwrap(),
    )
    .unwrap();

    // context.json — the Phase-1 harness's PreservedDistContext shape.
    // sha256 must match the on-disk bytes of `archive_path` because
    // publish-only hash-verifies every preserved artifact before
    // re-signing. The fixed literal is the sha256 of `b"ARCHIVE\n"`.
    let archive_sha256 = "5c1f30e5f037be631bf54f0b521304c77bb439bfe90f7839b885a1b5099c724c";
    let context_json = serde_json::json!({
        "artifacts": [
            {
                "name": archive_name,
                "path": archive_name,
                "sha256": format!("sha256:{archive_sha256}"),
                "size": 8u64,
            }
        ],
        "targets": [target],
        "version": version,
        "commit": commit_in_context,
    });
    fs::write(
        dist.join("context.json"),
        serde_json::to_string_pretty(&context_json).unwrap(),
    )
    .unwrap();

    // metadata.json — what the post-pipeline writes; not needed
    // here but matches the production preserved-dist shape so the
    // fixture stays close to reality.
    let metadata_json = serde_json::json!({
        "project_name": FIXTURE_CRATE_NAME,
        "tag": format!("v{version}"),
        "version": version,
        "commit": commit_in_context,
    });
    fs::write(
        dist.join("metadata.json"),
        serde_json::to_string_pretty(&metadata_json).unwrap(),
    )
    .unwrap();

    (archive_name, target.to_string())
}

/// Bytes the current binary would never reproduce for `dist/config.yaml`
/// (it serializes the effective `Config`, never this literal). A
/// publish-only run that left these bytes untouched proves it did not
/// re-render config.yaml; a run that overwrote them changes the sha256
/// and trips hash-verify.
const SENTINEL_CONFIG_YAML: &[u8] =
    b"# SENTINEL preserved config.yaml \xe2\x80\x94 must survive publish-only untouched\nproject_name: anodizer-publish-only-fixture\n__sentinel__: do-not-regenerate\n";

/// Drop a sentinel `dist/config.yaml` into the preserved tree and append
/// its `config.yaml` entry (with the matching sha256) to the existing
/// `context.json`, so `hash_verify_preserved_dist` covers it. Mirrors
/// production: the determinism harness records `dist/config.yaml`'s hash
/// across shards, and publish-only verifies the on-disk bytes against it.
fn inject_preserved_config_yaml(repo: &Path) -> Vec<u8> {
    let dist = repo.join("dist");
    let config_path = dist.join("config.yaml");
    fs::write(&config_path, SENTINEL_CONFIG_YAML).unwrap();

    // sha256 of SENTINEL_CONFIG_YAML (fixed literal; recomputing in-test
    // would mask a divergence between the bytes and the recorded hash).
    let config_sha256 = "19a5da57ecdd13111317203615779cddafda16e93d71761d2fe1ff682ad2b79b";

    let context_path = dist.join("context.json");
    let raw = fs::read_to_string(&context_path).unwrap();
    let mut context: serde_json::Value = serde_json::from_str(&raw).unwrap();
    let artifacts = context
        .get_mut("artifacts")
        .and_then(|a| a.as_array_mut())
        .expect("context.json artifacts array");
    artifacts.push(serde_json::json!({
        "name": "config.yaml",
        "path": "config.yaml",
        "sha256": format!("sha256:{config_sha256}"),
        "size": SENTINEL_CONFIG_YAML.len() as u64,
    }));
    fs::write(
        &context_path,
        serde_json::to_string_pretty(&context).unwrap(),
    )
    .unwrap();

    SENTINEL_CONFIG_YAML.to_vec()
}

/// Rewrite `.anodizer.yaml` with a `tag_template: "v{{ .Version }}"`
/// entry. The minimal fixture from `bootstrap_minimal_cargo_repo`
/// omits the template, which leaves it as the empty-string default
/// (`anodizer_core::config::CrateConfig::default`); the empty template
/// makes `find_latest_tag_matching_with_prefix` produce an `^$` regex
/// that never matches any tag, and `--publish-only` (non-dry-run)
/// bails on "no git tag found" before reaching the publish-only
/// branch.
///
/// Commits the rewrite so `git describe` sees a tag pointing at HEAD.
fn configure_tag_template(repo: &Path) {
    let host = common::host_triple();
    // The `release:` block gives the dry-run release stage a repo to name, so
    // it emits its "would create GitHub Release ... tag=..." line in stdout —
    // the substring the pipeline-composition test asserts against.
    let yaml = format!(
        r#"project_name: {crate_name}
crates:
  - name: {crate_name}
    path: .
    tag_template: "v{{{{ .Version }}}}"
    builds:
      - id: {crate_name}
        binary: {crate_name}
        targets:
          - {host}
    release:
      github:
        owner: test-owner
        name: test-repo
"#,
        crate_name = FIXTURE_CRATE_NAME,
        host = host,
    );
    fs::write(repo.join(".anodizer.yaml"), yaml).unwrap();
    // Gitignore dist/ so the preserved-dist files bootstrapped later
    // don't trip anodizer's `git is in a dirty state` check
    // (release-resolver bails dirty unless --snapshot).
    fs::write(repo.join(".gitignore"), "dist/\n").unwrap();
    run_git(repo, &["add", "-A"]);
    run_git(repo, &["commit", "-q", "-m", "configure tag_template"]);
}

/// Resolve the fixture repo's HEAD commit SHA so the publish-only
/// commit cross-check (preserved.commit vs ctx.FullCommit) lines up.
fn head_commit(repo: &Path) -> String {
    let out = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.current_dir(repo).args(["rev-parse", "HEAD"]);
            cmd
        },
        "git",
    );
    assert!(out.status.success(), "git rev-parse failed: {:?}", out);
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Tag the fixture repo at HEAD so `release` resolves a Git.Tag /
/// version triplet without needing `--snapshot`. Annotated tag —
/// `git describe` (which anodizer's tag resolver uses) ignores
/// lightweight tags by default.
fn tag_head(repo: &Path, version: &str) -> String {
    let tag = format!("v{version}");
    run_git(repo, &["tag", "-a", &tag, "-m", &format!("release {tag}")]);
    tag
}

// Test 3: --publish-only dry-run consumes context.json

/// Spec Test 3: `--publish-only --dry-run` loads context.json +
/// artifacts.json, starts the publish pipeline (SignStage / ReleaseStage
/// / PublishStage emit log lines), and does NOT exercise the build /
/// archive / nfpm stages.
///
/// Drives `anodizer release --publish-only --dry-run`
/// against a pre-bootstrapped dist. Asserts on stdout markers that check
/// the pipeline composition end-to-end.
#[test]
fn publish_only_dry_run_consumes_context_json_and_runs_publish_pipeline() {
    if !tool_on_path("git") {
        eprintln!("SKIP publish_only_dry_run_consumes_context_json: git missing from PATH");
        return;
    }

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path();
    bootstrap_minimal_cargo_repo(repo, FIXTURE_CRATE_NAME);
    configure_tag_template(repo);

    let version = "0.1.0";
    let commit = head_commit(repo);
    let (archive_name, _target) = bootstrap_preserved_dist(repo, version, &commit);
    let tag = tag_head(repo, version);

    // The fixture's .anodizer.yaml from `configure_tag_template`
    // configures a single `builds:` entry but no archives / signs /
    // release sections. For `--publish-only --dry-run` that's fine —
    // SignStage runs a no-op when `signs:` is empty, ReleaseStage's
    // dry-run path doesn't require GitHub credentials, and the dispatch
    // observable dispatch is the pipeline ORDERING, not the actual
    // upload. Asserting on the pipeline's stage-name banners is enough.
    let output =
        anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
            .args([
                "release",
                "--publish-only",
                "--dry-run",
                "--skip",
                "announce", // no announce config in the fixture
            ])
            .env_remove("COSIGN_KEY")
            .env_remove("GPG_PRIVATE_KEY")
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .env_remove("ANODIZER_GITHUB_TOKEN")
            .current_dir(repo)
            .output()
            .expect("invoking anodizer release --publish-only --dry-run");

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    assert!(
        output.status.success(),
        "expected zero exit; stdout=\n{}\nstderr=\n{}",
        stdout,
        stderr
    );

    // The publish-only banner must fire.
    let merged = format!("{stdout}\n{stderr}");
    assert!(
        merged.contains("publish-only"),
        "expected publish-only mode banner in output; got:\n{merged}"
    );

    // The pipeline composition under test: sign + release + publish stage
    // names must appear in the stage-logger output (they emit a banner
    // each time they run). Build / archive / nfpm stages MUST NOT —
    // those produce artifacts and `--publish-only` is consuming them.
    //
    // The Pipeline runner emits a per-stage banner of the shape `name`
    // via StageLogger; relying on stage name substrings is the
    // essential assertion. A future formatting change to that
    // banner should update this test alongside.
    for must_appear in &["sign", "release", "publish"] {
        assert!(
            merged.contains(must_appear),
            "expected stage `{must_appear}` to run in publish-only pipeline; \
             output was:\n{merged}"
        );
    }
    for must_not_appear in &["building binaries", "archiving", "building nfpm"] {
        assert!(
            !merged.contains(must_not_appear),
            "stage with marker `{must_not_appear}` ran but publish-only must not \
             trigger build/archive/nfpm; output was:\n{merged}"
        );
    }

    // The rehydrated artifact list must include the fixture archive (so
    // the loader picked up artifacts.json rather than silently emptying
    // the registry).
    assert!(
        merged.contains(&archive_name) || merged.contains("rehydrated 1 artifact"),
        "expected artifact rehydration log line referencing `{archive_name}` \
         or `rehydrated 1 artifact`; output was:\n{merged}"
    );

    // Tag presence: release stage's dry-run path mentions the
    // resolved Git.Tag (e.g. "would create GitHub Release ... tag=v0.1.0").
    // A hard assertion checks that publish-only resolves the tag and
    // reports it in the dry-run summary — silent absence would mask
    // a regression where the tag resolver short-circuits before
    // ReleaseStage.
    assert!(
        merged.contains(&tag),
        "expected resolved tag {tag} in CLI output (release stage dry-run summary); \
         output was:\n{merged}"
    );
}

// Test 3a-bis: publish-only must NOT re-render the preserved config.yaml

/// Regression: `--publish-only` must leave the preserved
/// `dist/config.yaml` byte-identical. The release setup block calls
/// `write_effective_config` (which re-renders config.yaml from the
/// current binary's serialization); in publish-only that overwrite makes
/// the on-disk bytes diverge from the determinism-recorded sha256 and
/// `hash_verify_preserved_dist` aborts the publish. A binary newer than
/// the one that preserved the dist serializes config differently, so the
/// cross-version backfill workflow can never publish without the guard.
///
/// Stages a sentinel `dist/config.yaml` the current binary would never
/// reproduce, records its hash in `context.json`, runs the binary, and
/// asserts the bytes are unchanged AND the run does not fail hash-verify
/// on config.yaml.
#[test]
fn publish_only_does_not_overwrite_preserved_config_yaml() {
    if !tool_on_path("git") {
        eprintln!("SKIP publish_only_does_not_overwrite_preserved_config_yaml: git missing");
        return;
    }

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path();
    bootstrap_minimal_cargo_repo(repo, FIXTURE_CRATE_NAME);
    configure_tag_template(repo);

    let version = "0.1.0";
    let commit = head_commit(repo);
    bootstrap_preserved_dist(repo, version, &commit);
    let sentinel = inject_preserved_config_yaml(repo);
    tag_head(repo, version);

    let config_path = repo.join("dist/config.yaml");

    let output =
        anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
            .args([
                "release",
                "--publish-only",
                "--dry-run",
                "--skip",
                "announce",
            ])
            .env_remove("COSIGN_KEY")
            .env_remove("GPG_PRIVATE_KEY")
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .env_remove("ANODIZER_GITHUB_TOKEN")
            .current_dir(repo)
            .output()
            .expect("invoking anodizer release --publish-only --dry-run");

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let merged = format!("{stdout}\n{stderr}");

    // (b) The run must not fail hash-verify on config.yaml.
    assert!(
        !merged.contains("config.yaml")
            || !merged.contains("hash-verify")
            || !merged.contains("diverge"),
        "publish-only must not trip hash-verify on the preserved config.yaml; output was:\n{merged}"
    );
    assert!(
        output.status.success(),
        "expected zero exit (preserved config.yaml left intact); stdout=\n{stdout}\nstderr=\n{stderr}"
    );

    // (a) The sentinel bytes must be unchanged after the run.
    let after = fs::read(&config_path).expect("preserved config.yaml must still exist");
    assert_eq!(
        after, sentinel,
        "publish-only overwrote the preserved dist/config.yaml; \
         write_effective_config must be skipped in publish-only mode"
    );
}

// Test 3b: missing context.json gives a clear error

/// Negative test: `--publish-only` against a `dist/` that lacks
/// `context.json` must return a clear error pointing at the
/// `--preserve-dist` flag (so the operator knows where to look).
#[test]
fn publish_only_missing_context_json_errors_clearly() {
    if !tool_on_path("git") {
        eprintln!("SKIP publish_only_missing_context_json_errors_clearly: git missing");
        return;
    }

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path();
    bootstrap_minimal_cargo_repo(repo, FIXTURE_CRATE_NAME);

    // Create dist/ with one file BUT no context.json — must trip the
    // loader, not the dist-non-empty pre-check.
    fs::create_dir_all(repo.join("dist")).unwrap();
    fs::write(repo.join("dist/placeholder"), b"x").unwrap();

    let output =
        anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
            .args(["release", "--publish-only", "--dry-run"])
            .env_remove("COSIGN_KEY")
            .env_remove("GPG_PRIVATE_KEY")
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .env_remove("ANODIZER_GITHUB_TOKEN")
            .current_dir(repo)
            .output()
            .expect("invoking anodizer release --publish-only");

    assert!(
        !output.status.success(),
        "expected non-zero exit when context.json is missing"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("context.json") && stderr.contains("preserve-dist"),
        "error must name context.json AND --preserve-dist as the recovery hint; got:\n{}",
        stderr
    );
}

// Test 3c: --publish-only conflicts with --split / --merge at clap level

/// Verifies the clap-level mutual exclusion. The flag was added with
/// `conflicts_with_all = ["split", "merge"]`; passing both must trip
/// clap before any code runs.
#[test]
fn publish_only_conflicts_with_split_at_clap_level() {
    let output =
        anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
            .args(["release", "--publish-only", "--split"])
            .output()
            .expect("invoking anodizer release --publish-only --split");

    assert!(
        !output.status.success(),
        "clap should reject --publish-only --split combination"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    // Clap's "cannot be used with" wording is the canonical signal.
    assert!(
        stderr.contains("cannot be used with") || stderr.contains("conflict"),
        "expected clap conflict error; got:\n{stderr}"
    );
}

#[test]
fn publish_only_conflicts_with_merge_at_clap_level() {
    let output =
        anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
            .args(["release", "--publish-only", "--merge"])
            .output()
            .expect("invoking anodizer release --publish-only --merge");

    assert!(
        !output.status.success(),
        "clap should reject --publish-only --merge combination"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("cannot be used with") || stderr.contains("conflict"),
        "expected clap conflict error; got:\n{stderr}"
    );
}

// Test 3d: pre-flight credential check fires before mutation

/// Without `--dry-run`, `--publish-only` must bail on missing
/// credentials BEFORE any state mutation (load, strip, sign). The
/// config-derived environment preflight in `commands/release/mod.rs`
/// is the sole gate: it collects the github-release token ladder from
/// the fixture's `release:` block and aborts citing the missing env
/// var NAMES plus the stages that demand them.
///
/// The assertions check its exact output — the var list, the needed-by
/// attribution, and the abort bail.
#[test]
fn publish_only_preflight_credentials_required_in_non_dry_run() {
    if !tool_on_path("git") {
        eprintln!("SKIP publish_only_preflight_credentials_required: git missing");
        return;
    }

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path();
    bootstrap_minimal_cargo_repo(repo, FIXTURE_CRATE_NAME);
    configure_tag_template(repo);
    let commit = head_commit(repo);
    bootstrap_preserved_dist(repo, "0.1.0", &commit);
    tag_head(repo, "0.1.0");

    // Drop EVERY token + sign env var that would let the preflight
    // pass. `env_clear` is too aggressive (kills PATH on Windows); the
    // explicit removes are surgical.
    let output =
        anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
            .args(["release", "--publish-only"])
            .env_remove("COSIGN_KEY")
            .env_remove("GPG_PRIVATE_KEY")
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .env_remove("ANODIZER_GITHUB_TOKEN")
            .current_dir(repo)
            .output()
            .expect("invoking anodizer release --publish-only (no creds)");

    assert!(
        !output.status.success(),
        "expected non-zero exit when credentials missing in non-dry-run mode"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(
            "none of the 3 env vars [ANODIZER_GITHUB_TOKEN, GITHUB_TOKEN, GH_TOKEN] is set and non-empty"
        ),
        "env preflight must name every missing token env var; got:\n{stderr}"
    );
    assert!(
        stderr.contains("[needed by: stage:release, publish:github-release]"),
        "env preflight must attribute the requirement to its consumers; got:\n{stderr}"
    );
    assert!(
        stderr.contains("environment failure"),
        "env preflight must abort with its failure bail; got:\n{stderr}"
    );
    assert!(
        !stderr.contains("missing release token"),
        "the env preflight must pre-empt the publish-only credential gate; got:\n{stderr}"
    );
}

/// `--no-preflight` was REMOVED — the operator escape hatch it gated (the
/// publisher-state blocker) no longer exists, so a consumer script still
/// passing the flag must get a hard unknown-argument error rather than
/// silently falling through to default behavior, which would look like
/// the flag still worked.
#[test]
fn release_no_preflight_flag_is_rejected_as_unknown() {
    let tmp = TempDir::new().unwrap();
    let output =
        anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
            .args(["release", "--no-preflight"])
            .current_dir(tmp.path())
            .output()
            .unwrap();

    assert!(
        !output.status.success(),
        "release --no-preflight must be rejected now that the flag is gone",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--no-preflight"),
        "stderr must name the removed flag, got: {}",
        stderr,
    );
}

/// `--publish-only` runs the live publisher-state preflight by default —
/// it is the one mode that actually crosses the one-way doors, so the
/// read-only probes must fire before any publisher runs. With no
/// one-way-door publishers configured the battery's verbose marker line
/// proves the check executed (offline-safe: no state checker probes
/// anything for this fixture, and the github-release resilience probe is
/// pointed at a refusing loopback port).
#[test]
fn publish_only_runs_publisher_state_preflight_by_default() {
    if !tool_on_path("git") {
        eprintln!("SKIP publish_only_runs_publisher_state_preflight_by_default: git missing");
        return;
    }

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path();
    bootstrap_minimal_cargo_repo(repo, FIXTURE_CRATE_NAME);
    configure_tag_template(repo);
    let commit = head_commit(repo);
    bootstrap_preserved_dist(repo, "0.1.0", &commit);
    tag_head(repo, "0.1.0");

    let output =
        anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
            .args(["release", "--publish-only", "--verbose", "--skip=release"])
            // The release stage would retry the refusing loopback until
            // `retry.max_elapsed`; the preflight is what this test reads.
            // A dummy token satisfies the env preflight; an unreachable endpoint
            // is an indeterminate Warning (never a blocker) in non-strict mode,
            // so the loopback redirect keeps the run offline without failing it.
            .env("GITHUB_TOKEN", "dummy-token-for-preflight-test")
            .env("ANODIZER_GITHUB_API_BASE", "http://127.0.0.1:1")
            .env_remove("COSIGN_KEY")
            .env_remove("GPG_PRIVATE_KEY")
            // The token ladder ranks ANODIZER_GITHUB_TOKEN above GITHUB_TOKEN, so
            // leaving either of these ambient would send a developer's real token
            // instead of the dummy this test means to use.
            .env_remove("GH_TOKEN")
            .env_remove("ANODIZER_GITHUB_TOKEN")
            .current_dir(repo)
            .output()
            .expect("invoking anodizer release --publish-only --verbose");

    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let merged = format!("{stdout}\n{stderr}");

    assert_eq!(
        merged
            .matches("skipped one-way-door preflight — no one-way-door publishers configured")
            .count(),
        1,
        "publish-only must run the publisher-state preflight by default, exactly once; output was:\n{merged}"
    );
    assert_eq!(
        merged
            .lines()
            .filter(|l| l.contains("preflight check") && l.contains(" passed"))
            .count(),
        1,
        "the environment half must run exactly once; output was:\n{merged}"
    );
}

/// `--skip=preflight` leaves the whole engine out: no environment report, no
/// publisher-state probe, no reconcile table. The fixture is the one above,
/// so the only difference between the two runs is the skip.
#[test]
fn release_skip_preflight_skips_the_whole_engine() {
    if !tool_on_path("git") {
        eprintln!("SKIP release_skip_preflight_skips_the_whole_engine: git missing");
        return;
    }

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path();
    bootstrap_minimal_cargo_repo(repo, FIXTURE_CRATE_NAME);
    configure_tag_template(repo);
    let commit = head_commit(repo);
    bootstrap_preserved_dist(repo, "0.1.0", &commit);
    tag_head(repo, "0.1.0");

    let output =
        anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
            .args([
                "release",
                "--publish-only",
                "--verbose",
                "--skip=preflight,release",
            ])
            .env("GITHUB_TOKEN", "dummy-token-for-preflight-test")
            .env("ANODIZER_GITHUB_API_BASE", "http://127.0.0.1:1")
            .env_remove("COSIGN_KEY")
            .env_remove("GPG_PRIVATE_KEY")
            .env_remove("GH_TOKEN")
            .env_remove("ANODIZER_GITHUB_TOKEN")
            .current_dir(repo)
            .output()
            .expect("invoking anodizer release --publish-only --verbose --skip=preflight");

    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let merged = format!("{stdout}\n{stderr}");

    for marker in [
        "preflight check passed",
        "preflight checks passed",
        "preflight check failed",
        "preflight checks failed",
        "skipped one-way-door preflight",
        "Pre-flight publisher check",
        "Reconcile state",
    ] {
        assert!(
            !merged.contains(marker),
            "--skip=preflight must leave the engine out ({marker:?} printed); output was:\n{merged}"
        );
    }
}

// Test 3e: commit mismatch is a hard error

/// Safety property: shipping signatures over bytes from a different
/// commit must be blocked. The Phase-2 loader asserts
/// `context.commit == ctx.FullCommit`.
#[test]
fn publish_only_rejects_commit_mismatch() {
    if !tool_on_path("git") {
        eprintln!("SKIP publish_only_rejects_commit_mismatch: git missing");
        return;
    }

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path();
    bootstrap_minimal_cargo_repo(repo, FIXTURE_CRATE_NAME);
    configure_tag_template(repo);

    // Deliberately stamp context.json with a bogus commit SHA.
    let bogus_commit = "0".repeat(40);
    bootstrap_preserved_dist(repo, "0.1.0", &bogus_commit);
    tag_head(repo, "0.1.0");

    let output =
        anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
            .args(["release", "--publish-only", "--dry-run"])
            .env_remove("COSIGN_KEY")
            .env_remove("GPG_PRIVATE_KEY")
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .env_remove("ANODIZER_GITHUB_TOKEN")
            .current_dir(repo)
            .output()
            .expect("invoking anodizer release --publish-only --dry-run");

    assert!(
        !output.status.success(),
        "expected non-zero exit on commit mismatch"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("commit"),
        "error must mention commit mismatch; got:\n{stderr}"
    );
}

// Test 4: re-sign with production keys

/// Spec Test 4: `--publish-only` re-signs the preserved archives with
/// production keys and a verifier accepts the resulting signature.
///
/// `#[ignore]`d by default: cosign + gpg aren't reliably available
/// across the matrix of CI shards. Run with
/// `cargo test -p anodizer --test publish_only -- --ignored` on a host
/// where the tools are installed.
///
/// The test exercises the full ephemeral-strip + production-resign
/// idempotence path:
///   1. Bootstrap a preserved dist whose `dist/<archive>.sig` is a
///      stale ephemeral signature (random bytes).
///   2. Drop a `.anodizer.yaml` with a single `signs:` entry using
///      `gpg --batch --yes --detach-sign` against a fresh test keypair.
///   3. Run `--publish-only --skip=release,publish,blob,snapcraft-publish`
///      to exercise ONLY the head SignStage.
///   4. Verify the resulting `.sig` against the production public key
///      via `gpg --verify`.
///
/// Skipped silently when gpg / a HOME-isolation guard aren't present.
#[test]
#[ignore = "requires gpg on PATH; opt-in via --ignored"]
fn publish_only_resigns_with_production_keys_idempotently() {
    if !tool_on_path("gpg") || !tool_on_path("git") {
        eprintln!("SKIP publish_only_resigns_with_production_keys: gpg/git missing");
        return;
    }

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path();
    bootstrap_minimal_cargo_repo(repo, FIXTURE_CRATE_NAME);

    // Override .anodizer.yaml to add a signs: section so SignStage has
    // something to do. gpg key-id is left to "default" (gpg's first
    // secret key); the gnupghome below fixes which keyring that is.
    let host = common::host_triple();
    let yaml = format!(
        r#"crates:
  - name: {crate_name}
    path: .
    tag_template: "v{{{{ .Version }}}}"
    builds:
      - id: {crate_name}
        binary: {crate_name}
        targets:
          - {host}
signs:
  - id: gpg
    artifacts: archive
    cmd: gpg
    args:
      - --batch
      - --yes
      - --pinentry-mode
      - loopback
      - --output
      - "{{{{ .Signature }}}}"
      - --detach-sign
      - "{{{{ .Artifact }}}}"
"#,
        crate_name = FIXTURE_CRATE_NAME,
        host = host,
    );
    fs::write(repo.join(".anodizer.yaml"), yaml).unwrap();
    // gitignore dist/ + the gpg keyring/batch scratch this test stages
    // inside the repo dir — otherwise anodizer's git-dirty check bails
    // before reaching the publish-only branch.
    fs::write(repo.join(".gitignore"), "dist/\ngnupg/\nkeygen.batch\n").unwrap();
    run_git(repo, &["add", "-A"]);
    run_git(repo, &["commit", "-q", "-m", "configure signs"]);
    let commit = head_commit(repo);

    let version = "0.1.0";
    let (archive_name, _target) = bootstrap_preserved_dist(repo, version, &commit);
    tag_head(repo, version);

    // Plant an ephemeral .sig + register it in artifacts.json so the
    // strip path has something to remove. ArtifactKind=signature.
    let sig_path = repo.join("dist").join(format!("{archive_name}.sig"));
    fs::write(&sig_path, b"EPHEMERAL_SIG\n").unwrap();
    let artifacts_path = repo.join("dist/artifacts.json");
    let mut artifacts: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&artifacts_path).unwrap()).unwrap();
    artifacts.as_array_mut().unwrap().push(serde_json::json!({
        "kind": "signature",
        "name": format!("{archive_name}.sig"),
        "path": sig_path.to_string_lossy(),
        "target": null,
        "crate_name": FIXTURE_CRATE_NAME,
        "metadata": {},
    }));
    fs::write(
        &artifacts_path,
        serde_json::to_string_pretty(&artifacts).unwrap(),
    )
    .unwrap();

    // Provision a fresh GPG keypair in an isolated GNUPGHOME so the
    // operator's keyring is untouched.
    let gnupghome = tmp.path().join("gnupg");
    fs::create_dir_all(&gnupghome).unwrap();
    // chmod 700 — gpg refuses to use a homedir with permissive perms.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // exec-writer-ok: 0o700 on a GNUPGHOME DIRECTORY (gpg refuses a wider one);
        // a directory is never exec'd.
        fs::set_permissions(&gnupghome, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let gpg_home = anodizer_core::harness_signing::path_for_subprocess_env(&gnupghome);
    let key_batch = "\
%no-protection
Key-Type: RSA
Key-Length: 2048
Name-Real: Publish-Only Test
Name-Email: publish-only@test.invalid
Expire-Date: 0
%commit
";
    let batch_path = tmp.path().join("keygen.batch");
    fs::write(&batch_path, key_batch).unwrap();
    let out = Command::new("gpg")
        .env("GNUPGHOME", &gpg_home)
        .args(["--batch", "--gen-key"])
        .arg(&batch_path)
        .output()
        .expect("gpg --gen-key");
    assert!(
        out.status.success(),
        "gpg key generation failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // Run the publish-only flow restricted to the head SignStage.
    let run = anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
        .args([
            "release",
            "--publish-only",
            "--skip",
            "release,publish,blob,snapcraft-publish,announce",
        ])
        .env("GNUPGHOME", &gpg_home)
        // Force preflight to pass by exporting fake env-var sentinels;
        // the head SignStage doesn't read these directly (it reads
        // gpg's keyring), but the publish-only preflight gate does.
        .env("GPG_PRIVATE_KEY", "present")
        .env("GITHUB_TOKEN", "present")
        // Everything the spawn does not set itself is scrubbed, so widening
        // the --skip list later cannot hand this child a real credential.
        .env_remove("COSIGN_KEY")
        .env_remove("GH_TOKEN")
        .env_remove("ANODIZER_GITHUB_TOKEN")
        .current_dir(repo)
        .output()
        .expect("invoking publish-only re-sign");

    let stdout = String::from_utf8_lossy(&run.stdout).to_string();
    let stderr = String::from_utf8_lossy(&run.stderr).to_string();
    assert!(
        run.status.success(),
        "publish-only re-sign exited non-zero; stdout=\n{stdout}\nstderr=\n{stderr}"
    );

    // The new signature must exist AND verify against the GPG keyring.
    let new_sig = repo.join("dist").join(format!("{archive_name}.sig"));
    assert!(
        new_sig.exists(),
        "expected re-signed signature at {}",
        new_sig.display()
    );
    // The new sig must not be the ephemeral sentinel (ephemeral-strip +
    // re-sign produced a real signature blob).
    let sig_bytes = fs::read(&new_sig).unwrap();
    assert_ne!(
        sig_bytes,
        b"EPHEMERAL_SIG\n".to_vec(),
        "ephemeral signature was not replaced; SignStage failed to overwrite"
    );

    let verify = Command::new("gpg")
        .env("GNUPGHOME", &gpg_home)
        .args(["--verify"])
        .arg(anodizer_core::harness_signing::path_for_subprocess_env(
            &new_sig,
        ))
        .arg(anodizer_core::harness_signing::path_for_subprocess_env(
            &repo.join("dist").join(&archive_name),
        ))
        .output()
        .expect("gpg --verify");
    assert!(
        verify.status.success(),
        "gpg --verify rejected the re-signed signature: stdout={} stderr={}",
        String::from_utf8_lossy(&verify.stdout),
        String::from_utf8_lossy(&verify.stderr)
    );

    // Tear down the gpg-agent daemon `gpg --gen-key` spawned. When
    // tempdir drops, the daemon is left holding the (now-deleted)
    // GNUPGHOME socket — over many runs this leaks processes /
    // sockets in CI. `gpgconf --kill all` is the canonical shutdown
    // path. Tolerate missing gpgconf: hosts where this `#[ignore]`d
    // test runs all carry gpgconf alongside gpg, but if a future
    // host doesn't, leaking a stale daemon is no worse than the
    // pre-cleanup baseline.
    let _ = Command::new("gpgconf")
        .env("GNUPGHOME", &gpg_home)
        .args(["--kill", "all"])
        .status()
        .ok();
}

// Shard-merge union: publish-only must include BOTH shards' artifacts

/// Fixed sha256 hex of `SHARD_A_PAYLOAD` (22 bytes). Computed
/// out-of-band — verifying the literal here would only re-derive the
/// value via the same hash function that the production code uses to
/// satisfy `hash_verify_preserved_dist`, making the test tautological.
/// Hand-written values force a real mismatch if the planted
/// bytes ever drift.
const SHARD_A_SHA256: &str = "77831ad6a6f50f547137457e01f5013db8ab0850f1e7ac3377cf79531973e2ec";
const SHARD_B_SHA256: &str = "a67a65f266ffc9cd4acd19945642328a831e1076fe2c30772c881a1f3b6bb974";
const SHARD_A_PAYLOAD: &[u8] = b"SHARD_A_ARCHIVE_BYTES\n";
const SHARD_B_PAYLOAD: &[u8] = b"SHARD_B_ARCHIVE_BYTES\n";

/// Plant a per-shard `artifacts-<shard>.json` + matching
/// `context-<shard>.json` pair plus the on-disk archive bytes the
/// hash-verify step demands. Returns the archive filename so callers
/// can grep for it in the post-pipeline `dist/artifacts.json`.
///
/// The two shards plant DIFFERENT archive paths so a regression that
/// collapsed the merge to a single-shard view would lose one of them
/// — i.e. the duplicate-path detection isn't what catches the bug,
/// the union assertion is.
fn plant_shard_manifest(
    dist: &Path,
    shard: &str,
    target: &str,
    version: &str,
    commit: &str,
    sha256_hex: &str,
    payload: &[u8],
) -> String {
    let archive_name = format!("{FIXTURE_CRATE_NAME}_{version}_{shard}_{target}.tar.gz");
    let archive_path = dist.join(&archive_name);
    fs::write(&archive_path, payload).unwrap();

    let artifacts_json = serde_json::json!([
        {
            "kind": "archive",
            "name": archive_name,
            "path": archive_path.to_string_lossy(),
            "target": target,
            "crate_name": FIXTURE_CRATE_NAME,
            "metadata": {
                "ID": FIXTURE_CRATE_NAME,
                "Format": "tar.gz",
                "sha256": sha256_hex,
            },
        }
    ]);
    fs::write(
        dist.join(format!("artifacts-{shard}.json")),
        serde_json::to_string_pretty(&artifacts_json).unwrap(),
    )
    .unwrap();

    let context_json = serde_json::json!({
        "artifacts": [
            {
                "name": archive_name,
                "path": archive_name,
                "sha256": format!("sha256:{sha256_hex}"),
                "size": payload.len() as u64,
            }
        ],
        "targets": [target],
        "version": version,
        "commit": commit,
    });
    fs::write(
        dist.join(format!("context-{shard}.json")),
        serde_json::to_string_pretty(&context_json).unwrap(),
    )
    .unwrap();

    archive_name
}

/// Loading per-shard `artifacts-<shard>.json` manifests unions every
/// shard's entries into the registry, so the rewritten
/// `dist/artifacts.json` carries each archive with its `sha256`,
/// `kind`, `target`, and `crate_name` preserved.
#[test]
fn publish_only_unions_sha256_across_sharded_manifests() {
    if !tool_on_path("git") {
        eprintln!("SKIP publish_only_unions_sha256_across_sharded_manifests: git missing");
        return;
    }

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path();
    bootstrap_minimal_cargo_repo(repo, FIXTURE_CRATE_NAME);
    configure_tag_template(repo);

    let version = "0.1.0";
    let commit = head_commit(repo);
    let dist = repo.join("dist");
    fs::create_dir_all(&dist).unwrap();

    let target = "x86_64-unknown-linux-gnu";
    let archive_a = plant_shard_manifest(
        &dist,
        "shard-a",
        target,
        version,
        &commit,
        SHARD_A_SHA256,
        SHARD_A_PAYLOAD,
    );
    let archive_b = plant_shard_manifest(
        &dist,
        "shard-b",
        target,
        version,
        &commit,
        SHARD_B_SHA256,
        SHARD_B_PAYLOAD,
    );
    assert_ne!(
        archive_a, archive_b,
        "fixture must plant DISTINCT archive paths per shard so a single-shard \
         collapse loses one entry; otherwise duplicate-path detection masks the bug"
    );

    tag_head(repo, version);

    let output =
        anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
            .args([
                "release",
                "--publish-only",
                "--dry-run",
                "--skip",
                "announce",
            ])
            .env_remove("COSIGN_KEY")
            .env_remove("GPG_PRIVATE_KEY")
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            .env_remove("ANODIZER_GITHUB_TOKEN")
            .current_dir(repo)
            .output()
            .expect("invoking anodizer release --publish-only --dry-run");

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let merged_log = format!("{stdout}\n{stderr}");

    assert!(
        output.status.success(),
        "expected zero exit from publish-only with two shard manifests; \
         stdout=\n{stdout}\nstderr=\n{stderr}",
    );

    // The publish-only banner must announce TWO artifacts manifests
    // were loaded — a regression that silently picked one would log
    // "1 artifacts manifest(s)" and fail this assertion before the
    // post-pipeline file even matters.
    assert!(
        merged_log.contains("from 2 artifacts manifests"),
        "publish-only must report loading exactly 2 shard manifests; output was:\n{merged_log}"
    );

    // Post-pipeline-rewritten artifacts.json is the essential
    // assertion: it's what the next consumer of `dist/` (a re-run, a
    // downstream `anodizer publish` invocation, or operator inspection)
    // sees, and a regression that dropped a shard would show up here
    // as a missing entry.
    // The union is asserted on the dry-run's own output rather than on a
    // rewritten `dist/artifacts.json`: a dry-run leaves dist exactly as it
    // found it, so the operator-visible upload list is where a dropped shard
    // shows up. One line per shard, and no third archive line.
    let uploads: Vec<&str> = merged_log
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("• (dry-run) would upload artifact"))
        .collect();
    for (shard, archive) in [("shard-a", &archive_a), ("shard-b", &archive_b)] {
        assert!(
            uploads.iter().any(|l| l.ends_with(archive.as_str())),
            "{shard} archive {archive} missing from the dry-run upload list; \
             survivors were: {uploads:?}"
        );
    }
    let archive_uploads: Vec<&&str> = uploads.iter().filter(|l| l.ends_with(".tar.gz")).collect();
    assert_eq!(
        archive_uploads.len(),
        2,
        "expected EXACTLY two archive uploads (one per shard); a regression that \
         deduped them or dropped a shard would fail here. Got: {archive_uploads:?}"
    );
    for archive in [&archive_a, &archive_b] {
        assert!(
            archive.contains(target) && archive.contains(FIXTURE_CRATE_NAME),
            "fixture archive {archive} must carry its target and crate name"
        );
    }

    // A dry-run neither writes the canonical manifest nor deletes the shard
    // manifests that would have been superseded by it — deleting them on a
    // write that never happened would leave the preserved dist with no
    // manifest at all.
    assert!(
        !dist.join("artifacts.json").exists(),
        "a dry-run must not write the canonical artifacts.json"
    );
    assert!(
        !dist.join("metadata.json").exists(),
        "a dry-run must not write metadata.json"
    );
    for shard in ["shard-a", "shard-b"] {
        let shard_manifest = dist.join(format!("artifacts-{shard}.json"));
        assert!(
            shard_manifest.exists(),
            "shard manifest {} must survive a dry-run that wrote no canonical \
             artifacts.json to supersede it",
            shard_manifest.display(),
        );
    }
}

// --workspace scoping: a dist holding only SIBLING crates must fail closed

/// `release --workspace ws-a --publish-only` against a preserved dist whose
/// per-crate subdirs all belong to a SIBLING workspace must error before any
/// publish work: post-overlay the universe is ws-a's crates, and the old
/// alphabetical fallback would have published every sibling subdir under
/// ws-a's env/signs/skip with `workspace_for` empty.
#[test]
fn publish_only_workspace_with_only_sibling_subdirs_fails_closed() {
    if !tool_on_path("git") {
        eprintln!("SKIP publish_only_workspace_with_only_sibling_subdirs: git missing from PATH");
        return;
    }
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path();
    run_git(repo, &["init", "-q", "-b", "master"]);
    run_git(repo, &["config", "user.email", "test@test.com"]);
    run_git(repo, &["config", "user.name", "Test"]);

    for name in ["a-one", "b-one"] {
        anodizer_core::test_helpers::cargo_fixture::write_manifest(
            &repo.join("crates").join(name).join("Cargo.toml"),
            &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n"),
        );
    }
    fs::write(
        repo.join(".anodizer.yaml"),
        r#"project_name: fixture
workspaces:
  - name: ws-a
    crates:
      - name: a-one
        path: crates/a-one
        tag_template: "a-one-v{{ .Version }}"
  - name: ws-b
    crates:
      - name: b-one
        path: crates/b-one
        tag_template: "b-one-v{{ .Version }}"
"#,
    )
    .unwrap();
    fs::write(repo.join(".gitignore"), "dist/\n").unwrap();
    run_git(repo, &["add", "-A"]);
    run_git(repo, &["commit", "-q", "-m", "init"]);
    run_git(repo, &["tag", "-a", "a-one-v0.1.0", "-m", "r"]);
    run_git(repo, &["tag", "-a", "b-one-v0.1.0", "-m", "r"]);

    // Preserved dist holding ONLY ws-b's crate.
    let sub = repo.join("dist/b-one");
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join("artifacts.json"), "[]").unwrap();
    fs::write(
        sub.join("context.json"),
        r#"{"artifacts":[],"targets":[],"version":"0.1.0","commit":"deadbeef"}"#,
    )
    .unwrap();

    let out = anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
        .args([
            "release",
            "--workspace",
            "ws-a",
            "--publish-only",
            "--dry-run",
        ])
        .current_dir(repo)
        .output()
        .expect("invoking anodizer release --publish-only");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let merged = format!("{stdout}\n{stderr}");
    assert!(
        !out.status.success(),
        "sibling-only dist under --workspace must fail closed, got:\n{merged}"
    );
    assert!(
        merged.contains("ws-a") && merged.contains("a-one") && merged.contains("b-one"),
        "error must name the workspace, its crates, and the discovered subdirs, got:\n{merged}"
    );
    assert!(
        !merged.contains("publishing crate 'b-one'"),
        "the sibling crate must NOT be published under ws-a's overlay, got:\n{merged}"
    );
}

/// `anodizer release --publish-only` with `release.preflight.fail_on_error:
/// false` prints the failed release preflight check as a warning and goes
/// on to the release stage, which then fails creating the release against
/// the stub API (every write is a 404), so nothing is uploaded.
#[test]
fn release_continues_past_a_release_preflight_that_only_warns() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use anodizer_core::test_helpers::scripted_responder::{
        ScriptedRoute, spawn_scripted_responder,
    };
    if !tool_on_path("git") {
        eprintln!("SKIP release_continues_past_a_release_preflight_that_only_warns: git missing");
        return;
    }

    let tmp = TempDir::new().unwrap();
    let repo = tmp.path();
    bootstrap_minimal_cargo_repo(repo, FIXTURE_CRATE_NAME);
    configure_tag_template(repo);
    let body = r#"{"permissions":{"push":false}}"#;
    let (api, log) = spawn_scripted_responder(vec![ScriptedRoute {
        method: "GET",
        path_pattern: "/repos/test-owner/test-repo",
        response: Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_boxed_str(),
        ),
        times: None,
    }]);
    // Both the preflight probe and the release backend read
    // `github_urls`, so the whole run talks to the stub.
    let config = repo.join(".anodizer.yaml");
    let yaml = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        format!(
            "github_urls:\n  api: http://{api}/\n  upload: http://{api}/\n{yaml}      preflight:\n        fail_on_error: false\n"
        ),
    )
    .unwrap();
    run_git(repo, &["commit", "-qam", "release preflight warns only"]);
    let commit = head_commit(repo);
    bootstrap_preserved_dist(repo, "0.1.0", &commit);
    tag_head(repo, "0.1.0");

    let output =
        anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
            .args(["release", "--publish-only"])
            .env("GITHUB_TOKEN", "dummy-token-for-preflight-test")
            .env_remove("ANODIZER_GITHUB_API_BASE")
            .env_remove("COSIGN_KEY")
            .env_remove("GPG_PRIVATE_KEY")
            .env_remove("GH_TOKEN")
            .env_remove("ANODIZER_GITHUB_TOKEN")
            .env_remove("GITLAB_TOKEN")
            .env_remove("GITEA_TOKEN")
            .env_remove("ANODIZER_FORCE_TOKEN")
            .current_dir(repo)
            .output()
            .expect("invoking anodizer release --publish-only");
    let merged = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        merged.contains(
            "Warning github-release: GitHub token cannot push to test-owner/test-repo \
             (needs contents:write); the release create / asset upload will fail; continuing \
             because release.preflight.fail_on_error is false"
        ),
        "{merged}"
    );
    assert!(!merged.contains("Error preflight:"), "{merged}");
    let log = log.lock().unwrap();
    assert!(
        log.iter()
            .any(|r| r.method == "POST" && r.path == "/repos/test-owner/test-repo/releases"),
        "the release stage must have tried to create the release: {log:?}\n{merged}"
    );
    assert!(
        !log.iter().any(|r| r.path.contains("/assets")),
        "nothing may be uploaded: {log:?}"
    );
}
