//! Integration tests for `anodizer preflight` (the config-derived
//! environment preflight command).
//!
//! Drives the real binary against a synthesized fixture repo whose config
//! demands things the host cannot satisfy, asserting:
//!   - collect-all: failures from independent sources (publisher SSH key,
//!     sbom tool, cosign key material) all appear in ONE run;
//!   - the exit code is non-zero when anything is missing;
//!   - secret VALUES never appear in the output — only env-var names;
//!   - `--json` emits a machine-readable report with the same failures.
//!
//! Skips cleanly on hosts without git (fixture bootstrap needs it), same
//! convention as `publish_only.rs`.
//!
//! The reconcile-sweep block at the bottom drives the same binary against a
//! LOCAL package feed, so the whole "does this version's publisher state gate
//! the run?" decision — position resolution, sweep skip, probe, exit code —
//! is asserted end to end without touching a real registry.
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

use std::process::Command;
use tempfile::TempDir;

mod common;
use common::{bootstrap_minimal_cargo_repo, run_git, tool_on_path};

const FIXTURE_CRATE_NAME: &str = "anodizer-preflight-fixture";

/// Sentinel that must NEVER appear in preflight output: it is the VALUE of
/// an env var the config requires (a malformed cosign key, so the check
/// fails and the failure message is exercised, not just the happy path).
const SECRET_SENTINEL: &str = "SUPERSECRET-PREFLIGHT-SENTINEL-VALUE";

fn write_fixture_config(dir: &std::path::Path) {
    // Four independent failure sources:
    //   publish.aur  -> PF_MISSING_AUR_KEY unset        (env-missing)
    //   publish.npm  -> NPM_TOKEN unset                 (env-missing)
    //   sboms.cmd    -> tool that cannot exist on PATH  (tool-missing)
    //   signs env:// -> PF_COSIGN_KEY set but malformed (bad key material)
    //
    // aur and npm are BOTH publishers, so a `--publishers` allowlist can
    // select one and deselect the other in a single run — the allowlist test
    // asserts the selected publisher's requirement survives while the
    // deselected one drops.
    let yaml = format!(
        r#"project_name: {FIXTURE_CRATE_NAME}
crates:
  - name: {FIXTURE_CRATE_NAME}
    path: .
    publish:
      aur:
        private_key: "{{{{ .Env.PF_MISSING_AUR_KEY }}}}"
npms:
  - scope: "@pf"
    registry: "http://127.0.0.1:1/"
uploads:
  - name: mirror
    target: "http://127.0.0.1:1/{{{{ .ProjectName }}}}/{{{{ .ArtifactName }}}}"
    signature: true
signs:
  - artifacts: checksum
    cmd: cosign
    args: ["sign-blob", "--key", "env://PF_COSIGN_KEY", "{{{{ .Artifact }}}}"]
binary_signs:
  - cmd: cosign
    args: ["sign-blob", "--key", "env://PF_BINARY_COSIGN_KEY", "{{{{ .Artifact }}}}"]
sboms:
  - cmd: pf-definitely-not-a-real-tool-9z
"#
    );
    std::fs::write(dir.join(".anodizer.yaml"), yaml).unwrap();
}

fn run_preflight(dir: &std::path::Path, extra_args: &[&str]) -> std::process::Output {
    anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
        .registries_refused()
        .current_dir(dir)
        .arg("preflight")
        .args(extra_args)
        // The malformed-but-SET secrets: their NAMEs may appear, VALUEs must not.
        // PF_COSIGN_KEY backs the `signs:` slice; PF_BINARY_COSIGN_KEY backs the
        // `binary_signs:` slice — distinct env vars so each slice's gate is
        // asserted independently.
        .env("PF_COSIGN_KEY", SECRET_SENTINEL)
        .env("PF_BINARY_COSIGN_KEY", SECRET_SENTINEL)
        .env_remove("PF_MISSING_AUR_KEY")
        // Unset on the child only (never the test process) so the npm
        // publisher's token requirement deterministically reads as missing;
        // the allowlist test asserts this appears for the SELECTED npm
        // publisher. Per-child env keeps the test-isolation guard satisfied.
        .env_remove("NPM_TOKEN")
        .output()
        .expect("spawn anodizer preflight")
}

#[test]
fn preflight_collects_all_failures_and_exits_nonzero() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let tmp = TempDir::new().unwrap();
    bootstrap_minimal_cargo_repo(tmp.path(), FIXTURE_CRATE_NAME);
    write_fixture_config(tmp.path());

    let out = run_preflight(tmp.path(), &[]);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    assert!(
        !out.status.success(),
        "preflight must exit non-zero on failures; output:\n{combined}"
    );
    // Collect-all: every independent failure source present in ONE run.
    assert!(
        combined.contains("PF_MISSING_AUR_KEY"),
        "missing publisher SSH key env var not reported:\n{combined}"
    );
    assert!(
        combined.contains("pf-definitely-not-a-real-tool-9z"),
        "missing sbom tool not reported:\n{combined}"
    );
    assert!(
        combined.contains("PF_COSIGN_KEY"),
        "malformed cosign key env var not reported:\n{combined}"
    );
    // Secret hygiene: the VALUE of the set-but-invalid key never leaks.
    assert!(
        !combined.contains(SECRET_SENTINEL),
        "preflight output echoed a secret value:\n{combined}"
    );
}

#[test]
fn preflight_json_reports_same_failures() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let tmp = TempDir::new().unwrap();
    bootstrap_minimal_cargo_repo(tmp.path(), FIXTURE_CRATE_NAME);
    write_fixture_config(tmp.path());

    let out = run_preflight(tmp.path(), &["--json"]);
    assert!(!out.status.success(), "non-zero exit expected");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let json_start = stdout.find('{').expect("JSON object in stdout");
    let report: serde_json::Value =
        serde_json::from_str(stdout[json_start..].trim()).expect("valid JSON report");
    let failures = report["failures"].as_array().expect("failures array");
    assert!(
        failures.len() >= 3,
        "expected at least 3 failures, got: {failures:?}"
    );
    let kinds: Vec<&str> = failures.iter().filter_map(|f| f["kind"].as_str()).collect();
    assert!(kinds.contains(&"missing_env"), "kinds: {kinds:?}");
    assert!(kinds.contains(&"missing_tool"), "kinds: {kinds:?}");
    assert!(kinds.contains(&"bad_key_material"), "kinds: {kinds:?}");
    assert!(
        !stdout.contains(SECRET_SENTINEL),
        "JSON output echoed a secret value"
    );
}

#[test]
fn preflight_skip_drops_stage_requirements() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let tmp = TempDir::new().unwrap();
    bootstrap_minimal_cargo_repo(tmp.path(), FIXTURE_CRATE_NAME);
    write_fixture_config(tmp.path());

    let out = run_preflight(tmp.path(), &["--skip=sign,sbom,publish"]);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !combined.contains("pf-definitely-not-a-real-tool-9z"),
        "skipped sbom stage still contributed requirements:\n{combined}"
    );
    assert!(
        !combined.contains("PF_COSIGN_KEY"),
        "skipped sign stage still contributed signs requirements:\n{combined}"
    );
    assert!(
        !combined.contains("PF_BINARY_COSIGN_KEY"),
        "skipped sign stage still contributed binary_signs requirements:\n{combined}"
    );
    assert!(
        !combined.contains("PF_MISSING_AUR_KEY"),
        "skipped publish still contributed requirements:\n{combined}"
    );
}

/// `preflight --publishers <name>` mirrors `release --publishers`: a
/// non-empty allowlist SELECTS the named publisher and DESELECTS every other
/// one, in a single pass. The fixture configures two publishers — `npm` and
/// `aur` — so one run proves BOTH directions of the allowlist:
///   - SELECTED (`npm`): its `NPM_TOKEN` requirement SURVIVES the allowlist
///     and appears in the report as `[needed by: publish:npm]`;
///   - DESELECTED (`aur`): its `PF_MISSING_AUR_KEY` requirement is DROPPED.
///
/// Crucially, NO `--skip` is passed: the `--publishers npm` allowlist ALONE
/// must auto-deselect the `signs:` requirements (its only consumers —
/// github-release / blob / artifactory — are all deselected), so the malformed
/// `PF_COSIGN_KEY` cosign demand vanishes without a hand-skip. This is exactly
/// the requirement set the npm-provenance job validates with
/// `preflight --publish-only --publishers npm` and zero `--skip`.
#[test]
fn preflight_publishers_allowlist_keeps_selected_drops_deselected_publisher() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let tmp = TempDir::new().unwrap();
    bootstrap_minimal_cargo_repo(tmp.path(), FIXTURE_CRATE_NAME);
    write_fixture_config(tmp.path());

    // Allowlist `npm` with NO `--skip`: npm is SELECTED (its token requirement
    // must survive), the configured-but-unselected `aur` publisher is
    // DESELECTED (its key requirement must vanish), and the `signs:` slice
    // self-deselects because every signature consumer is deselected.
    let out = run_preflight(tmp.path(), &["--publish-only", "--publishers=npm"]);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    // SELECTED publisher: requirement survives the allowlist AND is attributed
    // to the npm publisher source, not merely present by coincidence.
    assert!(
        combined.contains("NPM_TOKEN"),
        "allowlist-selected npm publisher's token requirement was dropped:\n{combined}"
    );
    assert!(
        combined.contains("publish:npm"),
        "npm token requirement not attributed to the selected npm publisher:\n{combined}"
    );
    // DESELECTED publisher: its requirement is gone.
    assert!(
        !combined.contains("PF_MISSING_AUR_KEY"),
        "allowlist-deselected aur publisher still demanded its key:\n{combined}"
    );
    assert!(
        !combined.contains("publish:aur"),
        "deselected aur publisher still attributed a requirement source:\n{combined}"
    );
    // The signs slice self-deselects (no consumer selected) WITHOUT a
    // hand-skip, so its cosign key demand is gone.
    assert!(
        !combined.contains("PF_COSIGN_KEY"),
        "--publishers npm must auto-deselect the signs requirements (no --skip):\n{combined}"
    );
    // The binary_signs slice hangs off the SAME consumer set, so its DISTINCT
    // cosign key demand is ALSO gone WITHOUT a hand-skip — this is the second
    // half of the npm-clean invariant.
    assert!(
        !combined.contains("PF_BINARY_COSIGN_KEY"),
        "--publishers npm must auto-deselect the binary_signs requirements (no --skip):\n{combined}"
    );
    // Neither sign slice contributes anything: every signature consumer is
    // deselected, so no `stage:sign` requirement may appear at all.
    assert!(
        !combined.contains("stage:sign"),
        "the sign slices must contribute nothing under --publish-only --publishers npm:\n{combined}"
    );
    assert!(
        !combined.contains("stage:release") && !combined.contains("publish:github-release"),
        "github-release must auto-deselect under --publishers npm (no --skip):\n{combined}"
    );
}

/// Under `--publish-only` with an EMPTY `--publishers` allowlist BOTH signature
/// requirements must survive: `publisher_deselected` short-circuits to the denylist,
/// which never names a signature consumer, and a binary signature is a release
/// asset of the same job. Guards the gate against over-firing and silently
/// shipping a release with no signatures.
#[test]
fn preflight_publish_only_empty_allowlist_keeps_both_sign_requirements() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let tmp = TempDir::new().unwrap();
    bootstrap_minimal_cargo_repo(tmp.path(), FIXTURE_CRATE_NAME);
    write_fixture_config(tmp.path());

    // No allowlist, no skip, publish-only: neither slice's consumers are
    // deselected, so both cosign key demands (malformed PF_COSIGN_KEY and
    // PF_BINARY_COSIGN_KEY) requirement.
    let out = run_preflight(tmp.path(), &["--publish-only"]);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        combined.contains("PF_COSIGN_KEY"),
        "publish-only empty allowlist must keep the signs requirements:\n{combined}"
    );
    assert!(
        combined.contains("PF_BINARY_COSIGN_KEY"),
        "publish-only empty allowlist must keep the binary_signs requirements:\n{combined}"
    );
}

/// The MAIN-job invariant under the REAL binary: the full release pipeline
/// (no `--publish-only`; the main job runs `release --skip=npm`, i.e. the FULL
/// scope with an empty allowlist) must KEEP BOTH sign requirements — `signs:` AND
/// `binary_signs:` — so the binaries that ship are still signed.
#[test]
fn preflight_full_scope_keeps_both_sign_requirements() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let tmp = TempDir::new().unwrap();
    bootstrap_minimal_cargo_repo(tmp.path(), FIXTURE_CRATE_NAME);
    write_fixture_config(tmp.path());

    // FULL scope (no --publish-only), empty allowlist: BOTH sign slices run.
    let out = run_preflight(tmp.path(), &[]);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        combined.contains("PF_COSIGN_KEY"),
        "full-scope run must keep the signs requirements:\n{combined}"
    );
    assert!(
        combined.contains("PF_BINARY_COSIGN_KEY"),
        "full-scope run must keep the binary_signs requirements (main-job binary signing preserved):\n{combined}"
    );
}

/// The `uploads` publisher consumes the `signs:` sidecars when an entry sets
/// `signature: true`, so it is a member of `signs_consumers()`. Selecting it
/// ALONE (every OTHER consumer deselected) must KEEP the `signs:` requirements — its
/// cosign key demand must survive — proving preflight stays in lockstep with
/// the fixed runtime. Before the fix, `uploads` was absent from the hard-coded
/// three-consumer conjunction, so `--publishers uploads` falsely dropped
/// `stage:sign` and the selected uploads publisher would mirror an unsigned set.
#[test]
fn preflight_publishers_uploads_keeps_signs_requirements() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let tmp = TempDir::new().unwrap();
    bootstrap_minimal_cargo_repo(tmp.path(), FIXTURE_CRATE_NAME);
    write_fixture_config(tmp.path());

    let out = run_preflight(tmp.path(), &["--publish-only", "--publishers=uploads"]);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    // The selected `uploads` publisher reads the signs sidecars, so the signs
    // requirements (and its cosign key demand) must NOT be deselected.
    assert!(
        combined.contains("PF_COSIGN_KEY"),
        "--publishers uploads must keep the signs requirements (uploads consumes the sidecars):\n{combined}"
    );
    assert!(
        combined.contains("stage:sign"),
        "the signs slice must contribute its requirements under --publishers uploads:\n{combined}"
    );
}

// Reconcile sweep: position resolution → probe-or-skip → exit code

const RECONCILE_CRATE_NAME: &str = "anodizer-reconcile-fixture";
const RECONCILE_TAG: &str = "v0.1.0";
const RECONCILE_VERSION: &str = "0.1.0";

/// A fixture whose ONLY publisher is chocolatey, pointed at a local OData feed
/// and marked `required: true` so its verdict reaches the exit gate. `api_key`
/// is inline so the run demands no publisher secret from the environment and
/// the only thing that can drive a non-zero exit is the reconcile verdict.
fn write_reconcile_fixture_config(dir: &std::path::Path, feed: &str) {
    let yaml = format!(
        r#"project_name: {RECONCILE_CRATE_NAME}
crates:
  - name: {RECONCILE_CRATE_NAME}
    path: .
    tag_template: "v{{{{ .Version }}}}"
    publish:
      chocolatey:
        required: true
        api_key: fixture-key
        source_repo: "{feed}"
"#
    );
    std::fs::write(dir.join(".anodizer.yaml"), yaml).unwrap();
}

/// An OData row for [`RECONCILE_VERSION`] in the REJECTED moderation state —
/// the one feed shape chocolatey's `reconcile()` maps to `diverged`, and
/// therefore the one that must reach the exit gate when the sweep applies.
fn rejected_feed_response() -> String {
    let body = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<entry>
  <id>http://example.com/api/v2/Packages(Id='{RECONCILE_CRATE_NAME}',Version='{RECONCILE_VERSION}')</id>
  <m:properties>
    <d:PackageHash>deadbeef==</d:PackageHash>
    <d:PackageHashAlgorithm>SHA512</d:PackageHashAlgorithm>
    <d:PackageStatus>Rejected</d:PackageStatus>
    <d:IsApproved>false</d:IsApproved>
  </m:properties>
</entry>"#
    );
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

/// Bootstrap a repo whose tag `v0.1.0` sits `commits_after` commits behind
/// HEAD, with the reconcile fixture config pointed at a local feed that answers
/// every request with a REJECTED row. Returns the temp dir and the feed's
/// request counter.
fn reconcile_fixture(
    commits_after: usize,
) -> (TempDir, std::sync::Arc<std::sync::atomic::AtomicU32>) {
    let tmp = TempDir::new().unwrap();
    bootstrap_minimal_cargo_repo(tmp.path(), RECONCILE_CRATE_NAME);
    // One run asks the feed up to three times — the publisher-state probe,
    // the credential probe against the service document, and the reconcile
    // sweep — plus one spare, which keeps a retry from falling through to the
    // final phase's 503 that would read as "absent" and quietly turn a
    // divergence assertion into a false pass.
    let (addr, calls) =
        anodizer_core::test_helpers::responder::spawn_oneshot_http_responder_with(|_| {
            vec![rejected_feed_response(); 4]
        });
    write_reconcile_fixture_config(tmp.path(), &format!("http://{addr}"));
    run_git(tmp.path(), &["add", "-A"]);
    run_git(
        tmp.path(),
        &["commit", "-q", "-m", "reconcile fixture config"],
    );
    run_git(tmp.path(), &["tag", RECONCILE_TAG]);
    for i in 0..commits_after {
        run_git(
            tmp.path(),
            &["commit", "-q", "--allow-empty", "-m", &format!("after-{i}")],
        );
    }
    (tmp, calls)
}

/// Run the reconcile fixture's preflight, returning `(output, reconcile rows)`.
fn run_reconcile_preflight(
    dir: &std::path::Path,
    env: &[(&str, &str)],
) -> (std::process::Output, Vec<serde_json::Value>) {
    let (out, report) = run_reconcile_preflight_json(dir, env);
    let rows = report["reconcile"]
        .as_array()
        .expect("reconcile array")
        .clone();
    (out, rows)
}

/// Run the reconcile fixture's preflight, returning the whole `--json` report.
fn run_reconcile_preflight_json(
    dir: &std::path::Path,
    env: &[(&str, &str)],
) -> (std::process::Output, serde_json::Value) {
    let mut cmd =
        anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"));
    cmd.current_dir(dir)
        .args(["preflight", "--json", "--publish-only"])
        .arg("--publishers=chocolatey");
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn anodizer preflight");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let json_start = stdout
        .find('{')
        .unwrap_or_else(|| panic!("no JSON object in stdout: {stdout}"));
    let report: serde_json::Value =
        serde_json::from_str(stdout[json_start..].trim()).expect("valid JSON report");
    (out, report)
}

/// End-to-end, HEAD one `feat:` commit PAST `v0.1.0`: the version this tree
/// would release is the planned `0.2.0`, so that is what both the
/// publisher-state probe and the sweep ask the feed about — never the `0.1.0`
/// the context resolved from the last tag. The planned tag does not exist, so
/// the sweep applies and probes it.
#[test]
fn preflight_probes_the_planned_version_on_an_untagged_head() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    if !tool_on_path("xmllint") {
        eprintln!("skipping: xmllint not on PATH (chocolatey's tool requirement)");
        return;
    }
    let (tmp, calls) = reconcile_fixture(0);
    run_git(
        tmp.path(),
        &["commit", "-q", "--allow-empty", "-m", "feat: something new"],
    );
    let (out, report) = run_reconcile_preflight_json(tmp.path(), &[]);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();

    let entries = report["publishers"]["entries"]
        .as_array()
        .unwrap_or_else(|| panic!("publisher entries in the JSON report: {report}"));
    assert_eq!(entries.len(), 1, "one chocolatey entry: {entries:?}");
    assert_eq!(entries[0]["publisher"], "chocolatey");
    assert_eq!(
        entries[0]["version"], "0.2.0",
        "the publisher probe must ask about the planned version; stderr:\n{stderr}"
    );
    let rows = report["reconcile"].as_array().expect("reconcile array");
    assert_eq!(rows.len(), 1, "expected one publisher row, got: {rows:?}");
    assert_eq!(
        rows[0]["publisher"], "chocolatey",
        "the sweep must probe the planned version: {rows:?}"
    );
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        3,
        "the publisher state probe, the credential probe and the sweep each ask the feed once"
    );
}

/// The previous tag is what the REMOTE still carries, as it is for
/// `anodizer tag`: a tag deleted on the remote for a re-cut survives in this
/// clone, and a plan read off local tags alone would bump past the version
/// the remote will cut. `v0.2.0` is gone from the remote, so the plan bumps
/// from `v0.1.0` and arrives at `0.2.0` again.
#[test]
fn preflight_plans_from_the_tags_the_remote_still_has() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    if !tool_on_path("xmllint") {
        eprintln!("skipping: xmllint not on PATH (chocolatey's tool requirement)");
        return;
    }
    let (origin, _calls) = reconcile_fixture(0);
    run_git(
        origin.path(),
        &["commit", "-q", "--allow-empty", "-m", "feat: one"],
    );
    run_git(origin.path(), &["tag", "v0.2.0"]);

    let clone = TempDir::new().unwrap();
    let out = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.args(["clone", "-q"])
                .arg(origin.path())
                .arg(clone.path());
            cmd
        },
        "git",
    );
    assert!(out.status.success(), "clone: {out:?}");
    run_git(clone.path(), &["config", "user.email", "test@test.com"]);
    run_git(clone.path(), &["config", "user.name", "Test"]);
    run_git(origin.path(), &["tag", "-d", "v0.2.0"]);
    run_git(
        clone.path(),
        &["commit", "-q", "--allow-empty", "-m", "feat: two"],
    );

    let (out, report) = run_reconcile_preflight_json(clone.path(), &[]);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let entries = report["publishers"]["entries"]
        .as_array()
        .unwrap_or_else(|| panic!("publisher entries in the JSON report: {report}"));
    assert_eq!(
        entries[0]["version"], "0.2.0",
        "the plan must bump from the remote's newest tag; stderr:\n{stderr}"
    );
}

/// A chocolatey fixture whose feed answers 404 to everything, for the tests
/// about the version derivation, where the feed is beside the point: the sweep reads
/// `absent`, and no env half requirement is missing.
fn quiet_choco_fixture() -> (TempDir, std::net::SocketAddr) {
    let tmp = TempDir::new().unwrap();
    bootstrap_minimal_cargo_repo(tmp.path(), RECONCILE_CRATE_NAME);
    let (addr, _requests) =
        anodizer_core::test_helpers::scripted_responder::spawn_scripted_responder(vec![]);
    write_reconcile_fixture_config(tmp.path(), &format!("http://{addr}"));
    run_git(tmp.path(), &["add", "-A"]);
    (tmp, addr)
}

fn run_verbose_preflight(dir: &std::path::Path) -> (std::process::Output, String) {
    let out = anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
        .current_dir(dir)
        .args([
            "preflight",
            "--verbose",
            "--publish-only",
            "--publishers=chocolatey",
        ])
        .output()
        .expect("spawn anodizer preflight");
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    (out, stderr)
}

/// A repository with no commits still gets a report: the git-info failure
/// takes the same lenient arm nightly and snapshot take, the plan fails on
/// the empty log and says so, and the sweep still runs on the first version.
#[test]
fn preflight_reports_on_a_repository_with_no_commits() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    if !tool_on_path("xmllint") {
        eprintln!("skipping: xmllint not on PATH (chocolatey's tool requirement)");
        return;
    }
    let (tmp, _addr) = quiet_choco_fixture();
    // Unborn branch: the files stay in the index, the log is empty.
    run_git(tmp.path(), &["update-ref", "-d", "refs/heads/master"]);
    let (out, stderr) = run_verbose_preflight(tmp.path());
    assert!(
        stderr.contains("could not detect git info in preflight mode, using defaults:"),
        "the lenient arm must take over; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("could not plan the next version:")
            && stderr.contains("publisher probes use the current version 0.0.0"),
        "the plan arm must degrade; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("Reconcile state") && stderr.contains("chocolatey"),
        "the report must still print; stderr:\n{stderr}"
    );
    assert!(
        out.status.success(),
        "no git error may abort the command; status {:?}; stderr:\n{stderr}",
        out.status
    );
}

/// A tag git cannot place (here a tag on a blob) keeps the current
/// version: the note is printed and the report still follows.
#[test]
fn preflight_keeps_the_current_version_when_the_tag_cannot_be_placed() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    if !tool_on_path("xmllint") {
        eprintln!("skipping: xmllint not on PATH (chocolatey's tool requirement)");
        return;
    }
    let (tmp, _addr) = quiet_choco_fixture();
    run_git(tmp.path(), &["commit", "-q", "-m", "init"]);
    let blob = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = Command::new("git");
            cmd.args(["rev-parse", "HEAD:Cargo.toml"])
                .current_dir(tmp.path());
            cmd
        },
        "git",
    );
    let blob = String::from_utf8_lossy(&blob.stdout).trim().to_string();
    run_git(tmp.path(), &["tag", RECONCILE_TAG, &blob]);
    run_git(
        tmp.path(),
        &["commit", "-q", "--allow-empty", "-m", "feat: one"],
    );
    let (out, stderr) = run_verbose_preflight(tmp.path());
    assert!(
        stderr.contains(&format!(
            "could not locate tag {RECONCILE_TAG} relative to HEAD:"
        )) && stderr.contains(&format!(
            "publisher probes use the current version {RECONCILE_VERSION}"
        )),
        "the tag-position arm must degrade; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("Reconcile state") && stderr.contains("chocolatey"),
        "the report must still print; stderr:\n{stderr}"
    );
    assert!(
        out.status.success(),
        "status {:?}; stderr:\n{stderr}",
        out.status
    );
}

/// A plan that fails keeps the current version: the empty repository above
/// covers the git failure inside `plan_next_version`; this one is the same
/// arm with a tag in place and HEAD past it, so the plan is really asked.
#[test]
fn preflight_keeps_the_current_version_when_the_plan_fails() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    if !tool_on_path("xmllint") {
        eprintln!("skipping: xmllint not on PATH (chocolatey's tool requirement)");
        return;
    }
    let (tmp, _addr) = quiet_choco_fixture();
    run_git(tmp.path(), &["commit", "-q", "-m", "init"]);
    run_git(tmp.path(), &["tag", RECONCILE_TAG]);
    run_git(
        tmp.path(),
        &["commit", "-q", "--allow-empty", "-m", "feat: one"],
    );
    // The plan reads the commit log through git's own `log`, which refuses
    // a `log.showSignature` it cannot parse; the context build never reads
    // that key, so only the plan fails.
    run_git(tmp.path(), &["config", "log.showSignature", "not-a-bool"]);
    let (out, stderr) = run_verbose_preflight(tmp.path());
    assert!(
        stderr.contains("could not plan the next version:")
            && stderr.contains(&format!(
                "publisher probes use the current version {RECONCILE_VERSION}"
            )),
        "the plan arm must degrade; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "skipped — {RECONCILE_TAG} is already released and HEAD has advanced past it, so \
             this run does not publish that version"
        )),
        "an unplanned tree must not claim a release signal either way; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("Reconcile state") && stderr.contains("chocolatey"),
        "the report must still print; stderr:\n{stderr}"
    );
    assert!(
        out.status.success(),
        "status {:?}; stderr:\n{stderr}",
        out.status
    );
}

/// A shallow checkout whose `HEAD` is not tagged is refused before any probe:
/// its history ends before the last tag, so the plan would keep the version
/// the last release published and every changed crate would read `diverged`
/// (cfgd's release run 37383248541, on a depth-1 `actions/checkout`). The
/// same tree with its full history plans the bump.
#[test]
fn preflight_refuses_to_plan_from_a_shallow_checkout() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    if !tool_on_path("xmllint") {
        eprintln!("skipping: xmllint not on PATH (chocolatey's tool requirement)");
        return;
    }
    let (tmp, _addr) = quiet_choco_fixture();
    run_git(tmp.path(), &["commit", "-q", "-m", "init"]);
    run_git(tmp.path(), &["tag", RECONCILE_TAG]);
    run_git(
        tmp.path(),
        &["commit", "-q", "--allow-empty", "-m", "feat: one"],
    );
    let shallow = TempDir::new().unwrap();
    let origin = format!("file://{}", tmp.path().display());
    run_git(
        shallow.path(),
        &[
            "clone", "-q", "--depth", "1", "--branch", "master", &origin, ".",
        ],
    );
    let (out, stderr) = run_verbose_preflight(shallow.path());
    assert!(
        stderr.contains("this checkout is shallow and HEAD's history does not reach the last tag")
            && stderr.contains("git fetch --unshallow"),
        "the refusal must name the remedy; stderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("Reconcile state") && !stderr.contains("publisher probes use"),
        "nothing may be probed from a shallow checkout; stderr:\n{stderr}"
    );
    assert!(
        !out.status.success(),
        "a shallow checkout must exit non-zero; stderr:\n{stderr}"
    );

    // The same clone, unshallowed, plans the bump the full tree plans.
    run_git(shallow.path(), &["fetch", "-q", "--unshallow", "--tags"]);
    let (out, stderr) = run_verbose_preflight(shallow.path());
    assert!(
        stderr.contains("publisher probes use the planned version 0.2.0 (v0.1.0 → v0.2.0)"),
        "the unshallowed clone must plan; stderr:\n{stderr}"
    );
    assert!(
        out.status.success(),
        "status {:?}; stderr:\n{stderr}",
        out.status
    );
}

/// A depth-1 clone of a repository that has never been tagged is not refused:
/// the tag is missing from the clone AND from the remote, so there is no last
/// release the truncation could be hiding, and the first version is planned
/// the way a full clone plans it.
#[test]
fn preflight_plans_the_first_version_from_a_shallow_checkout_of_an_untagged_repository() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    if !tool_on_path("xmllint") {
        eprintln!("skipping: xmllint not on PATH (chocolatey's tool requirement)");
        return;
    }
    let (tmp, _addr) = quiet_choco_fixture();
    run_git(tmp.path(), &["commit", "-q", "-m", "feat: first"]);
    // The full tree's own plan is the oracle for the shallow clone's.
    let (_, full_stderr) = run_verbose_preflight(tmp.path());
    let planned = full_stderr
        .lines()
        .find(|l| l.contains("publisher probes use the planned version"))
        .unwrap_or_else(|| panic!("the full tree plans the first version; stderr:\n{full_stderr}"))
        .trim()
        .to_string();
    assert!(
        planned.contains("((none) → v"),
        "a first version: {planned}"
    );

    let shallow = TempDir::new().unwrap();
    let origin = format!("file://{}", tmp.path().display());
    run_git(
        shallow.path(),
        &[
            "clone", "-q", "--depth", "1", "--branch", "master", &origin, ".",
        ],
    );
    let (out, stderr) = run_verbose_preflight(shallow.path());
    assert!(
        !stderr.contains("this checkout is shallow"),
        "a never-tagged repository is not refused; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains(&planned),
        "the shallow clone must plan what the full tree plans ({planned}); stderr:\n{stderr}"
    );
    assert!(
        out.status.success(),
        "status {:?}; stderr:\n{stderr}",
        out.status
    );
}

/// A shallow clone deep enough to hold the last tag plans the bump a full
/// clone plans: the refusal is about history that does not reach the tag,
/// not about shallowness itself.
#[test]
fn preflight_plans_from_a_shallow_checkout_that_reaches_the_last_tag() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    if !tool_on_path("xmllint") {
        eprintln!("skipping: xmllint not on PATH (chocolatey's tool requirement)");
        return;
    }
    let (tmp, _addr) = quiet_choco_fixture();
    run_git(tmp.path(), &["commit", "-q", "-m", "init"]);
    run_git(tmp.path(), &["tag", RECONCILE_TAG]);
    run_git(
        tmp.path(),
        &["commit", "-q", "--allow-empty", "-m", "feat: one"],
    );
    let shallow = TempDir::new().unwrap();
    let origin = format!("file://{}", tmp.path().display());
    run_git(
        shallow.path(),
        &[
            "clone", "-q", "--depth", "2", "--branch", "master", &origin, ".",
        ],
    );
    run_git(shallow.path(), &["fetch", "-q", "--depth", "2", "--tags"]);
    let (out, stderr) = run_verbose_preflight(shallow.path());
    assert!(
        !stderr.contains("this checkout is shallow"),
        "a shallow clone that reaches the tag is not refused; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("publisher probes use the planned version 0.2.0 (v0.1.0 → v0.2.0)"),
        "the depth-2 clone must plan; stderr:\n{stderr}"
    );
    assert!(
        out.status.success(),
        "status {:?}; stderr:\n{stderr}",
        out.status
    );
}

/// Clone `origin_dir` at depth 1 into a fresh directory.
fn depth_one_clone(origin_dir: &std::path::Path) -> TempDir {
    let shallow = TempDir::new().unwrap();
    let origin = format!("file://{}", origin_dir.display());
    run_git(
        shallow.path(),
        &[
            "clone", "-q", "--depth", "1", "--branch", "master", &origin, ".",
        ],
    );
    shallow
}

/// Assert that `shallow` is refused before any probe, and that the same
/// clone with its whole history plans `planned`.
fn assert_refused_until_unshallowed(shallow: &std::path::Path, planned: &str) {
    let (out, stderr) = run_verbose_preflight(shallow);
    assert!(
        stderr.contains("this checkout is shallow and HEAD's history does not reach the last tag"),
        "the shallow clone must be refused; stderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("Reconcile state") && !stderr.contains("publisher probes use"),
        "nothing may be probed from a shallow checkout; stderr:\n{stderr}"
    );
    assert!(
        !out.status.success(),
        "a shallow checkout must exit non-zero; stderr:\n{stderr}"
    );

    run_git(shallow, &["fetch", "-q", "--unshallow", "--tags"]);
    let (out, stderr) = run_verbose_preflight(shallow);
    assert!(
        stderr.contains(&format!(
            "publisher probes use the planned version {planned}"
        )),
        "the unshallowed clone must plan {planned}; stderr:\n{stderr}"
    );
    assert!(
        out.status.success(),
        "status {:?}; stderr:\n{stderr}",
        out.status
    );
}

/// A depth-1 clone holds no tag at all, so the context's tag is the synthetic
/// `v0.0.0` whatever family the repository releases under. A crate tagging as
/// `app-v…` is still refused: the remote's `app-v0.1.0` is a tag of a family
/// the config declares.
#[test]
fn preflight_refuses_a_shallow_checkout_of_a_prefixed_tag_family() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    if !tool_on_path("xmllint") {
        eprintln!("skipping: xmllint not on PATH (chocolatey's tool requirement)");
        return;
    }
    let tmp = TempDir::new().unwrap();
    bootstrap_minimal_cargo_repo(tmp.path(), RECONCILE_CRATE_NAME);
    let (addr, _requests) =
        anodizer_core::test_helpers::scripted_responder::spawn_scripted_responder(vec![]);
    std::fs::write(
        tmp.path().join(".anodizer.yaml"),
        format!(
            r#"project_name: {RECONCILE_CRATE_NAME}
crates:
  - name: {RECONCILE_CRATE_NAME}
    path: .
    tag_template: "app-v{{{{ .Version }}}}"
    publish:
      chocolatey:
        required: true
        api_key: fixture-key
        source_repo: "http://{addr}"
"#
        ),
    )
    .unwrap();
    run_git(tmp.path(), &["add", "-A"]);
    run_git(tmp.path(), &["commit", "-q", "-m", "init"]);
    run_git(tmp.path(), &["tag", "app-v0.1.0"]);
    run_git(
        tmp.path(),
        &["commit", "-q", "--allow-empty", "-m", "feat: one"],
    );
    let shallow = depth_one_clone(tmp.path());
    assert_refused_until_unshallowed(shallow.path(), "0.2.0 (app-v0.1.0 → app-v0.2.0)");
}

/// A two-crate workspace with no `tag_template`, so each crate tags in its
/// own `<name>-v` family: `tags` are cut on the first commit, then one
/// `feat:` commit on `fx-core` follows.
fn per_crate_workspace_fixture(tags: &[&str]) -> TempDir {
    let tmp = TempDir::new().unwrap();
    std::fs::write(
        tmp.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"fx-core\", \"fx-cli\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    for name in ["fx-core", "fx-cli"] {
        let dir = tmp.path().join(name);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        )
        .unwrap();
        std::fs::write(dir.join("src/lib.rs"), "").unwrap();
    }
    let (addr, _requests) =
        anodizer_core::test_helpers::scripted_responder::spawn_scripted_responder(vec![]);
    std::fs::write(
        tmp.path().join(".anodizer.yaml"),
        format!(
            r#"project_name: fx
crates:
  - name: fx-core
    path: fx-core
    publish:
      chocolatey:
        required: true
        api_key: fixture-key
        source_repo: "http://{addr}"
  - name: fx-cli
    path: fx-cli
"#
        ),
    )
    .unwrap();
    run_git(tmp.path(), &["init", "-q", "-b", "master"]);
    run_git(tmp.path(), &["config", "user.email", "test@test.com"]);
    run_git(tmp.path(), &["config", "user.name", "Test"]);
    run_git(tmp.path(), &["add", "-A"]);
    run_git(tmp.path(), &["commit", "-q", "-m", "workspace fixture"]);
    for tag in tags {
        run_git(tmp.path(), &["tag", tag]);
    }
    std::fs::write(tmp.path().join("fx-core/src/lib.rs"), "// one\n").unwrap();
    run_git(tmp.path(), &["add", "-A"]);
    run_git(tmp.path(), &["commit", "-q", "-m", "feat: one"]);
    tmp
}

/// The per-crate shape of the same hole: no crate writes a `tag_template`,
/// so each tags in its own `<name>-v` family and none of the remote's tags
/// starts with the `v` of the synthetic `v0.0.0`.
#[test]
fn preflight_refuses_a_shallow_checkout_of_a_per_crate_workspace() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    if !tool_on_path("xmllint") {
        eprintln!("skipping: xmllint not on PATH (chocolatey's tool requirement)");
        return;
    }
    let tmp = per_crate_workspace_fixture(&["fx-core-v0.1.0", "fx-cli-v0.1.0"]);
    let shallow = depth_one_clone(tmp.path());
    assert_refused_until_unshallowed(shallow.path(), "0.2.0 (fx-core-v0.1.0 → fx-core-v0.2.0)");
}

/// A per-crate workspace releases in its crates' families only. A repo-level
/// `v1.0.0` the remote still holds from before the split is not one the plan
/// bumps from, so a shallow clone holding none of the per-crate tags plans
/// each crate's first version instead of being refused for it.
#[test]
fn preflight_plans_a_shallow_per_crate_workspace_past_an_old_repo_level_tag() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    if !tool_on_path("xmllint") {
        eprintln!("skipping: xmllint not on PATH (chocolatey's tool requirement)");
        return;
    }
    let origin = per_crate_workspace_fixture(&["v1.0.0"]);

    let shallow = depth_one_clone(origin.path());
    let (out, stderr) = run_verbose_preflight(shallow.path());
    assert!(
        !stderr.contains("this checkout is shallow and HEAD's history does not reach the last tag"),
        "a repo-level tag is not of a per-crate family; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("publisher probes use the planned version"),
        "the shallow clone must plan; stderr:\n{stderr}"
    );
    assert!(
        out.status.success(),
        "status {:?}; stderr:\n{stderr}",
        out.status
    );
}

/// A shallow checkout with no `origin` is asked of the remotes it has:
/// `upstream` holding the last tag refuses it, and the clone with no remote
/// at all is refused because nothing can be asked.
#[test]
fn preflight_consults_every_remote_of_a_shallow_checkout_without_an_origin() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    if !tool_on_path("xmllint") {
        eprintln!("skipping: xmllint not on PATH (chocolatey's tool requirement)");
        return;
    }
    let (tmp, _addr) = quiet_choco_fixture();
    run_git(tmp.path(), &["commit", "-q", "-m", "init"]);
    run_git(tmp.path(), &["tag", RECONCILE_TAG]);
    run_git(
        tmp.path(),
        &["commit", "-q", "--allow-empty", "-m", "feat: one"],
    );
    let shallow = depth_one_clone(tmp.path());
    run_git(shallow.path(), &["remote", "rename", "origin", "upstream"]);
    let (out, stderr) = run_verbose_preflight(shallow.path());
    assert!(
        stderr.contains("this checkout is shallow and HEAD's history does not reach the last tag")
            && !out.status.success(),
        "the tag on `upstream` hides the last release; stderr:\n{stderr}"
    );

    run_git(shallow.path(), &["remote", "remove", "upstream"]);
    let (out, stderr) = run_verbose_preflight(shallow.path());
    assert!(
        stderr.contains("this checkout has no remote whose tags could be listed"),
        "the note must say no remote could be asked; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("this checkout is shallow and HEAD's history does not reach the last tag")
            && !out.status.success(),
        "a shallow checkout with no remote is refused; stderr:\n{stderr}"
    );
}

/// A shallow checkout whose push remote cannot be listed is refused, and the
/// verbose note that says why is one sentence.
#[test]
fn preflight_refuses_a_shallow_checkout_whose_remote_cannot_be_listed() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    if !tool_on_path("xmllint") {
        eprintln!("skipping: xmllint not on PATH (chocolatey's tool requirement)");
        return;
    }
    let (tmp, _addr) = quiet_choco_fixture();
    run_git(tmp.path(), &["commit", "-q", "-m", "feat: first"]);
    let shallow = depth_one_clone(tmp.path());
    let missing = shallow.path().join("no-such-remote.git");
    run_git(
        shallow.path(),
        &[
            "remote",
            "set-url",
            "origin",
            &missing.display().to_string(),
        ],
    );
    let (out, stderr) = run_verbose_preflight(shallow.path());
    // git's own error text spans several lines, so the note is read off the
    // whole stream: its opening, and its tail joined to the error by `); `.
    assert!(
        stderr.contains("could not list tags on remote 'origin' (")
            && stderr.contains(
                "); a shallow checkout cannot tell a never-tagged repository from a truncated one"
            ),
        "the note must print as one sentence; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("this checkout is shallow and HEAD's history does not reach the last tag")
            && !out.status.success(),
        "an unlistable remote is refused; stderr:\n{stderr}"
    );
}

/// An `origin` that cannot be listed falls back to local tags with a note,
/// and the plan still bumps.
#[test]
fn preflight_plans_from_local_tags_when_the_remote_cannot_be_listed() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    if !tool_on_path("xmllint") {
        eprintln!("skipping: xmllint not on PATH (chocolatey's tool requirement)");
        return;
    }
    let (tmp, _addr) = quiet_choco_fixture();
    run_git(tmp.path(), &["commit", "-q", "-m", "init"]);
    run_git(tmp.path(), &["tag", RECONCILE_TAG]);
    run_git(
        tmp.path(),
        &["commit", "-q", "--allow-empty", "-m", "feat: one"],
    );
    let missing = tmp.path().join("no-such-remote.git");
    run_git(
        tmp.path(),
        &["remote", "add", "origin", &missing.display().to_string()],
    );
    let (out, stderr) = run_verbose_preflight(tmp.path());
    assert!(
        stderr.contains("could not list tags on remote 'origin'")
            && stderr.contains("tags are read from this clone alone"),
        "the fallback note must print; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("publisher probes use the planned version 0.2.0 (v0.1.0 → v0.2.0)"),
        "local tags must still plan the bump; stderr:\n{stderr}"
    );
    assert!(
        out.status.success(),
        "status {:?}; stderr:\n{stderr}",
        out.status
    );
}

/// One `cargo publish --dry-run` for the whole selected set: a two-crate
/// lockstep workspace spawns exactly one, carrying `-p` for each crate. One
/// invocation is what lets cargo verify a crate against its sibling's local
/// package instead of the last released copy on crates.io.
///
/// Unix only: the stub is a `cargo.cmd` on Windows, and the binary's plain
/// `cargo` spawn resolves `.exe` alone there, so the real cargo would run.
#[test]
#[cfg(unix)]
fn preflight_runs_one_cargo_publish_simulation_per_crate() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let tmp = TempDir::new().unwrap();
    std::fs::write(
        tmp.path().join("Cargo.toml"),
        "[workspace]\nmembers = [\"fx-alpha\", \"fx-beta\"]\n\n[workspace.package]\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    for name in ["fx-alpha", "fx-beta"] {
        let dir = tmp.path().join(name);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion.workspace = true\nedition = \"2021\"\n"),
        )
        .unwrap();
        std::fs::write(dir.join("src/lib.rs"), "").unwrap();
    }
    std::fs::write(
        tmp.path().join(".anodizer.yaml"),
        r#"project_name: fx
crates:
  - name: fx-alpha
    path: fx-alpha
    tag_template: "v{{ .Version }}"
    publish:
      cargo: {}
  - name: fx-beta
    path: fx-beta
    tag_template: "v{{ .Version }}"
    publish:
      cargo: {}
"#,
    )
    .unwrap();
    run_git(tmp.path(), &["init", "-q"]);
    run_git(tmp.path(), &["config", "user.email", "test@test.com"]);
    run_git(tmp.path(), &["config", "user.name", "Test"]);
    run_git(tmp.path(), &["add", "-A"]);
    run_git(tmp.path(), &["commit", "-q", "-m", "workspace fixture"]);
    run_git(tmp.path(), &["tag", "v0.1.0"]);

    let (index, _requests) =
        anodizer_core::test_helpers::scripted_responder::spawn_scripted_responder(vec![]);
    let tools = anodizer_core::test_helpers::fake_tool::FakeToolDir::new();
    tools.tool("cargo").stdout("cargo 1.0.0\n").install();
    let path = std::env::join_paths(std::iter::once(tools.bin_dir().to_path_buf()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .expect("join PATH");
    let out = anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
        .current_dir(tmp.path())
        .args([
            "preflight",
            "--verbose",
            "--publish-only",
            "--publishers=cargo",
        ])
        .env("PATH", path)
        .env("ANODIZE_TEST_HARNESS", "1")
        .env(
            "ANODIZER_TEST_CRATES_IO_INDEX_BASE",
            format!("http://{index}"),
        )
        .env_remove("CARGO_REGISTRY_TOKEN")
        .output()
        .expect("spawn anodizer preflight");
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();

    let dry_runs: Vec<Vec<String>> = tools
        .calls("cargo")
        .into_iter()
        .filter(|argv| argv.first().map(String::as_str) == Some("publish"))
        .collect();
    assert_eq!(
        dry_runs.len(),
        1,
        "one cargo publish --dry-run for the whole set; got {dry_runs:?}; stderr:\n{stderr}"
    );
    let argv = &dry_runs[0];
    assert_eq!(&argv[..2], ["publish", "--dry-run"], "argv: {argv:?}");
    let mut packages: Vec<&str> = argv[2..]
        .chunks(2)
        .map(|pair| {
            assert_eq!(pair[0], "-p", "argv: {argv:?}");
            pair[1].as_str()
        })
        .collect();
    packages.sort_unstable();
    assert_eq!(
        packages,
        ["fx-alpha", "fx-beta"],
        "both crates ride the one invocation; stderr:\n{stderr}"
    );
}

/// The publisher half runs live inside the standalone: the crates.io state
/// probe and the `cargo publish --dry-run` simulation both fire, the
/// simulation exactly once. A context that presented itself as a
/// dry run skipped both, and a release invoked with `--skip=preflight`
/// relies on this command for them.
///
/// Unix only: the stub is a `cargo.cmd` on Windows, and the binary's plain
/// `cargo` spawn resolves `.exe` alone there, so the real cargo would run.
#[test]
#[cfg(unix)]
fn preflight_runs_the_cargo_publish_simulation_once() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let tmp = TempDir::new().unwrap();
    bootstrap_minimal_cargo_repo(tmp.path(), FIXTURE_CRATE_NAME);
    std::fs::write(
        tmp.path().join(".anodizer.yaml"),
        format!(
            r#"project_name: {FIXTURE_CRATE_NAME}
crates:
  - name: {FIXTURE_CRATE_NAME}
    path: .
    tag_template: "v{{{{ .Version }}}}"
    publish:
      cargo: {{}}
"#
        ),
    )
    .unwrap();
    run_git(tmp.path(), &["add", "-A"]);
    run_git(tmp.path(), &["commit", "-q", "-m", "cargo fixture config"]);
    run_git(tmp.path(), &["tag", "v0.1.0"]);

    // Every index route answers 404: nothing is published, so the simulation
    // reaches its dry-run step.
    let (index, _requests) =
        anodizer_core::test_helpers::scripted_responder::spawn_scripted_responder(vec![]);
    let tools = anodizer_core::test_helpers::fake_tool::FakeToolDir::new();
    tools.tool("cargo").stdout("cargo 1.0.0\n").install();
    let path = std::env::join_paths(std::iter::once(tools.bin_dir().to_path_buf()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .expect("join PATH");

    let out = anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
        .current_dir(tmp.path())
        .args([
            "preflight",
            "--verbose",
            "--publish-only",
            "--publishers=cargo",
        ])
        .env("PATH", path)
        .env("ANODIZE_TEST_HARNESS", "1")
        .env(
            "ANODIZER_TEST_CRATES_IO_INDEX_BASE",
            format!("http://{index}"),
        )
        .env_remove("CARGO_REGISTRY_TOKEN")
        .output()
        .expect("spawn anodizer preflight");
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();

    let dry_runs: Vec<Vec<String>> = tools
        .calls("cargo")
        .into_iter()
        .filter(|argv| argv.first().map(String::as_str) == Some("publish"))
        .collect();
    assert_eq!(
        dry_runs,
        vec![vec![
            "publish".to_string(),
            "--dry-run".to_string(),
            "-p".to_string(),
            FIXTURE_CRATE_NAME.to_string()
        ]],
        "one cargo publish --dry-run over the one crate; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains(&format!("checking cargo for '{FIXTURE_CRATE_NAME}@0.1.0'")),
        "the crates.io state probe must run; stderr:\n{stderr}"
    );
}

/// A nightly release asks the registries about the NIGHTLY version: the
/// version rewrite runs before the engine, so the state probe never asks
/// about the base tag the nightly derives from.
#[test]
fn release_nightly_probes_the_nightly_version() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    if !tool_on_path("xmllint") {
        eprintln!("skipping: xmllint not on PATH (chocolatey's tool requirement)");
        return;
    }
    let (tmp, _calls) = reconcile_fixture(0);
    let out = anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
        .current_dir(tmp.path())
        .args([
            "release",
            "--nightly",
            "--verbose",
            "--skip=build",
            "--publishers=chocolatey",
        ])
        .env("GITHUB_TOKEN", "dummy-token-for-preflight-test")
        .env("ANODIZER_GITHUB_API_BASE", "http://127.0.0.1:1")
        .env_remove("GH_TOKEN")
        .env_remove("ANODIZER_GITHUB_TOKEN")
        .output()
        .expect("spawn anodizer release --nightly");
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let probe = stderr
        .lines()
        .find(|l| l.contains("checking chocolatey for '"))
        .unwrap_or_else(|| panic!("no chocolatey state probe line; stderr:\n{stderr}"));
    assert!(
        probe.contains(&format!("{RECONCILE_CRATE_NAME}@0.1.1-")) && probe.contains("-nightly'"),
        "the probe must name the nightly version: {probe}"
    );
}

/// End-to-end, HEAD ADVANCED PAST the tag with no release signal: the
/// resolved version is the last released one, so the sweep must not run at
/// all. The observable proof is threefold — the feed is contacted only by the
/// publisher half (its state probe and its credential probe), the table
/// reports the whole-sweep skip marker
/// instead of a publisher row, and the command exits ZERO even though that
/// publisher is required and its feed row is a rejection.
#[test]
fn reconcile_sweep_skipped_end_to_end_when_head_advanced_past_the_tag() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    if !tool_on_path("xmllint") {
        eprintln!("skipping: xmllint not on PATH (chocolatey's tool requirement)");
        return;
    }
    let (tmp, calls) = reconcile_fixture(1);
    let (out, rows) = run_reconcile_preflight(tmp.path(), &[]);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    assert!(
        out.status.success(),
        "a skipped sweep must not gate the exit code; output:\n{combined}"
    );
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "a skipped sweep must not probe the registry; only the publisher half may"
    );
    assert_eq!(rows.len(), 1, "expected one marker row, got: {rows:?}");
    assert_eq!(rows[0]["publisher"], "*");
    assert_eq!(rows[0]["state"], "skipped");
    assert_eq!(rows[0]["blocking"], false);
    let detail = rows[0]["detail"].as_str().unwrap_or_default();
    assert_eq!(
        detail,
        format!(
            "{RECONCILE_TAG} is already released and HEAD has advanced past it with no \
             release signal, so this tree publishes nothing"
        ),
        "the marker must name the version and why nothing is published: {rows:?}"
    );
    // The page quotes the same detail for v0.22.2, in the text row and in
    // the JSON marker.
    let page = anodizer_core::test_helpers::docs_pages::read_docs_page("general/preflight.md");
    let quoted: Vec<String> = page
        .lines()
        .filter_map(|l| {
            let l = l.trim();
            l.strip_prefix("•   skipped — ")
                .or_else(|| {
                    l.strip_prefix("\"detail\": \"")
                        .and_then(|d| d.strip_suffix("\","))
                })
                .map(|d| d.replace("v0.22.2", RECONCILE_TAG))
        })
        .collect();
    let unplanned = format!(
        "{RECONCILE_TAG} is already released and HEAD has advanced past it, so this run \
         does not publish that version"
    );
    assert_eq!(
        quoted,
        vec![detail.to_string(), unplanned, detail.to_string()],
        "the page quotes the no-signal skip twice and the unplanned skip once"
    );
}

/// A repository in `mode` ("single", "lockstep", "per-crate",
/// "workspaces"): `fx-core`, and beside it `fx-cli` outside the single
/// mode, tagged at 0.1.0 in their families, then one commit `subject`
/// changing `fx-core` alone. `fx-core` publishes to a chocolatey feed that
/// answers 404.
fn signal_fixture(mode: &str, subject: &str) -> TempDir {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let crates: &[&str] = if mode == "single" {
        &["fx-core"]
    } else {
        &["fx-core", "fx-cli"]
    };
    let lockstep = mode == "lockstep";
    let members: Vec<String> = crates.iter().map(|c| format!("\"{c}\"")).collect();
    let package = if lockstep {
        "\n[workspace.package]\nversion = \"0.1.0\"\n"
    } else {
        ""
    };
    std::fs::write(
        dir.join("Cargo.toml"),
        format!(
            "[workspace]\nmembers = [{}]\nresolver = \"2\"\n{package}",
            members.join(", ")
        ),
    )
    .unwrap();
    let (addr, _requests) =
        anodizer_core::test_helpers::scripted_responder::spawn_scripted_responder(vec![]);
    let mut entries = String::new();
    for name in crates {
        std::fs::create_dir_all(dir.join(name).join("src")).unwrap();
        let version = if lockstep {
            "version.workspace = true".to_string()
        } else {
            "version = \"0.1.0\"".to_string()
        };
        std::fs::write(
            dir.join(name).join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\n{version}\nedition = \"2021\"\n"),
        )
        .unwrap();
        std::fs::write(dir.join(name).join("src/lib.rs"), "").unwrap();
        let template = match mode {
            "single" | "lockstep" => "    tag_template: \"v{{ Version }}\"\n".to_string(),
            _ => String::new(),
        };
        let publish = if *name == "fx-core" {
            format!(
                "    publish:\n      chocolatey:\n        required: true\n        api_key: fixture-key\n        source_repo: \"http://{addr}\"\n"
            )
        } else {
            String::new()
        };
        let entry = format!("  - name: {name}\n    path: {name}\n{template}{publish}");
        if mode == "workspaces" {
            entries.push_str(&format!("  - name: w{name}\n    crates:\n"));
            for line in entry.lines() {
                entries.push_str(&format!("    {line}\n"));
            }
        } else {
            entries.push_str(&entry);
        }
    }
    let key = if mode == "workspaces" {
        "workspaces"
    } else {
        "crates"
    };
    std::fs::write(
        dir.join(".anodizer.yaml"),
        format!("project_name: fx\n{key}:\n{entries}"),
    )
    .unwrap();
    run_git(dir, &["init", "-q", "-b", "master"]);
    run_git(dir, &["config", "user.email", "test@test.com"]);
    run_git(dir, &["config", "user.name", "Test"]);
    run_git(dir, &["add", "-A"]);
    run_git(dir, &["commit", "-q", "-m", "fixture"]);
    let tags: &[&str] = match mode {
        "single" | "lockstep" => &["v0.1.0"],
        _ => &["fx-core-v0.1.0", "fx-cli-v0.1.0"],
    };
    for tag in tags {
        run_git(dir, &["tag", tag]);
    }
    std::fs::write(dir.join("fx-core/src/lib.rs"), "// one\n").unwrap();
    run_git(dir, &["add", "-A"]);
    run_git(dir, &["commit", "-q", "-m", subject]);
    tmp
}

const CURRENT_VERSION_SUFFIX: &str = "; publisher probes use the current version";

/// The suffix naming the current version rides only on a skip line of a
/// run that found no plan: with a plan, an unchanged crate's skip line
/// stands alone and the probes use the planned version. The reconcile
/// sweep says nothing is published only when the plan found no release
/// signal.
#[test]
fn the_current_version_suffix_and_the_sweep_say_whether_a_plan_was_found_in_every_config_mode() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    if !tool_on_path("xmllint") {
        eprintln!("skipping: xmllint not on PATH (chocolatey's tool requirement)");
        return;
    }
    for mode in ["single", "lockstep", "per-crate", "workspaces"] {
        let tmp = signal_fixture(mode, "feat: one");
        let (out, stderr) = run_verbose_preflight(tmp.path());
        assert!(out.status.success(), "[{mode}] feat:\n{stderr}");
        assert!(
            stderr.contains("publisher probes use the planned version 0.2.0"),
            "[{mode}] a plan names its version:\n{stderr}"
        );
        assert!(
            !stderr.contains(CURRENT_VERSION_SUFFIX),
            "[{mode}] no skip line carries the current-version suffix beside a plan:\n{stderr}"
        );
        assert!(
            !stderr.contains("with no release signal"),
            "[{mode}] a planned run never says nothing is published:\n{stderr}"
        );
        if matches!(mode, "per-crate" | "workspaces") {
            assert!(
                stderr
                    .contains("skipped tag for crate 'fx-cli' — no changes since fx-cli-v0.1.0\n"),
                "[{mode}] the unchanged crate's skip line stands alone:\n{stderr}"
            );
        }

        let tmp = signal_fixture(mode, "chore: tidy");
        let (out, stderr) = run_verbose_preflight(tmp.path());
        assert!(out.status.success(), "[{mode}] chore:\n{stderr}");
        assert!(
            stderr.contains(&format!("{CURRENT_VERSION_SUFFIX} 0.1.0")),
            "[{mode}] with no plan the skip line names the current version:\n{stderr}"
        );
        assert!(
            !stderr.contains("publisher probes use the planned version"),
            "[{mode}] no plan is named:\n{stderr}"
        );
        if matches!(mode, "single" | "lockstep") {
            assert!(
                stderr.contains(
                    "v0.1.0 is already released and HEAD has advanced past it with no \
                     release signal, so this tree publishes nothing"
                ),
                "[{mode}] the sweep says nothing is published:\n{stderr}"
            );
        }
    }
}

/// End-to-end, HEAD EXACTLY AT the tag: the resolved version IS the version
/// this run would publish, so the sweep runs, the required publisher's
/// `diverged` verdict reaches the gate, and the command exits NON-ZERO with
/// the divergence bail.
#[test]
fn reconcile_sweep_probes_end_to_end_and_diverged_exits_nonzero_at_the_tag() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    if !tool_on_path("xmllint") {
        eprintln!("skipping: xmllint not on PATH (chocolatey's tool requirement)");
        return;
    }
    let (tmp, calls) = reconcile_fixture(0);
    let (out, rows) = run_reconcile_preflight(tmp.path(), &[]);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();

    assert!(
        !out.status.success(),
        "a required publisher's divergence must exit non-zero; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("diverged — the version is already published"),
        "the divergence bail must be what failed the run, not the environment gate: {stderr}"
    );
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        3,
        "the publisher state probe, the credential probe and the sweep each ask the feed once"
    );
    assert_eq!(rows.len(), 1, "expected one publisher row, got: {rows:?}");
    assert_eq!(rows[0]["publisher"], "chocolatey");
    assert_eq!(rows[0]["state"], "diverged");
    assert_eq!(rows[0]["blocking"], true);
}

/// End-to-end backfill canary: HEAD is a commit past `v0.1.0`, but
/// `ANODIZER_CURRENT_TAG` DECLARES `v0.1.0` as the version this run targets.
/// The staleness inference applies only to a tag anodizer picked itself, so the
/// sweep must run and the required divergence must still gate — the same tree
/// that skips in the inferred case.
#[test]
fn reconcile_sweep_probes_end_to_end_for_an_explicitly_declared_tag() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    if !tool_on_path("xmllint") {
        eprintln!("skipping: xmllint not on PATH (chocolatey's tool requirement)");
        return;
    }
    let (tmp, calls) = reconcile_fixture(1);
    let (out, rows) =
        run_reconcile_preflight(tmp.path(), &[("ANODIZER_CURRENT_TAG", RECONCILE_TAG)]);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();

    assert!(
        !out.status.success(),
        "a declared tag must be probed and its divergence must gate; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("diverged — the version is already published"),
        "the divergence bail must be what failed the run: {stderr}"
    );
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        3,
        "a declared tag must be probed even from a tree that has moved past it"
    );
    assert_eq!(rows.len(), 1, "expected one publisher row, got: {rows:?}");
    assert_eq!(rows[0]["publisher"], "chocolatey");
    assert_eq!(rows[0]["state"], "diverged");
}

/// Every GitHub-backed reconcile (scoop, homebrew, nix, krew — the ones that
/// answer "is there an open PR for this version" through the GitHub search
/// API) runs under the live standalone. When that API cannot be reached, each
/// one must report `unknown` and none may fail the run: an unreachable index
/// host is not a divergence, so the exit stays zero even though every
/// publisher is `required`.
#[test]
fn preflight_reports_unreachable_github_reconciles_as_unknown_without_failing() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    const PUBLISHERS: [&str; 4] = ["scoop", "homebrew", "nix", "krew"];
    let tmp = TempDir::new().unwrap();
    bootstrap_minimal_cargo_repo(tmp.path(), RECONCILE_CRATE_NAME);
    let mut yaml = format!(
        "project_name: {RECONCILE_CRATE_NAME}\ncrates:\n  - name: {RECONCILE_CRATE_NAME}\n    path: .\n    tag_template: \"v{{{{ .Version }}}}\"\n    publish:\n"
    );
    for publisher in PUBLISHERS {
        yaml.push_str(&format!(
            "      {publisher}:\n        required: true\n        repository:\n          owner: fixture-org\n          name: fixture-index\n          pull_request:\n            enabled: true\n"
        ));
        if publisher == "krew" {
            yaml.push_str("        short_description: \"fixture plugin\"\n");
        }
    }
    std::fs::write(tmp.path().join(".anodizer.yaml"), yaml).unwrap();
    run_git(tmp.path(), &["add", "-A"]);
    run_git(
        tmp.path(),
        &["commit", "-q", "-m", "github reconcile fixture"],
    );
    run_git(tmp.path(), &["tag", RECONCILE_TAG]);

    // Every request is refused at connect time, which is the failure shape
    // a reconcile must absorb as `unknown`.
    let dead = anodizer_core::test_helpers::refusing_addr::refusing_addr();

    let out = anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
        .current_dir(tmp.path())
        .args(["preflight", "--json", "--publish-only"])
        .arg(format!("--publishers={}", PUBLISHERS.join(",")))
        .env("GITHUB_TOKEN", "dummy-token-for-preflight-test")
        .env("ANODIZER_GITHUB_API_BASE", format!("http://{dead}"))
        .env_remove("GH_TOKEN")
        .env_remove("ANODIZER_GITHUB_TOKEN")
        .output()
        .expect("spawn anodizer preflight");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let json_start = stdout
        .find('{')
        .unwrap_or_else(|| panic!("no JSON object in stdout: {stdout}\nstderr:\n{stderr}"));
    let report: serde_json::Value =
        serde_json::from_str(stdout[json_start..].trim()).expect("valid JSON report");
    let rows = report["reconcile"].as_array().expect("reconcile array");

    assert!(
        out.status.success(),
        "an unreachable GitHub API must not fail the preflight; stderr:\n{stderr}"
    );
    assert_eq!(
        rows.len(),
        PUBLISHERS.len(),
        "one row per publisher: {rows:?}"
    );
    for publisher in PUBLISHERS {
        let row = rows
            .iter()
            .find(|r| r["publisher"] == publisher)
            .unwrap_or_else(|| panic!("no reconcile row for {publisher}: {rows:?}"));
        assert_eq!(row["state"], "unknown", "{publisher}: {row}");
        assert_eq!(row["blocking"], false, "{publisher}: {row}");
        assert!(
            row["detail"]
                .as_str()
                .is_some_and(|d| d.contains("PR search failed")),
            "{publisher}'s row must say the search failed: {row}"
        );
    }
}

const RELEASE_PREFLIGHT_CONTINUES: &str =
    "; continuing because release.preflight.fail_on_error is false";

type RequestLogs = std::sync::Arc<
    std::sync::Mutex<Vec<anodizer_core::test_helpers::scripted_responder::RequestLog>>,
>;

/// An API answering each `(path, body)` GET with a 200 JSON body, and every
/// other request with a 404.
fn json_api(routes: Vec<(&'static str, String)>) -> (std::net::SocketAddr, RequestLogs) {
    use anodizer_core::test_helpers::scripted_responder::{
        ScriptedRoute, spawn_scripted_responder,
    };
    spawn_scripted_responder(
        routes
            .into_iter()
            .map(|(path, body)| ScriptedRoute {
                method: "GET",
                path_pattern: path,
                response: Box::leak(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .into_boxed_str(),
                ),
                times: None,
            })
            .collect(),
    )
}

/// A GitHub API that grants push on `myorg/open` and denies it on
/// `myorg/myapp`, so one fixture can hold a crate that passes the
/// release preflight beside one that fails it.
fn push_access_api_logged() -> (std::net::SocketAddr, RequestLogs) {
    json_api(vec![
        (
            "/repos/myorg/open",
            r#"{"permissions":{"push":true}}"#.to_string(),
        ),
        (
            "/repos/myorg/myapp",
            r#"{"permissions":{"push":false}}"#.to_string(),
        ),
    ])
}

fn push_access_api() -> std::net::SocketAddr {
    push_access_api_logged().0
}

/// How many requests the API saw for `path`.
fn requests_for(log: &RequestLogs, path: &str) -> usize {
    log.lock()
        .unwrap()
        .iter()
        .filter(|r| r.path == path)
        .count()
}

/// The `release:` block of a crate that releases to `myorg/<repo>`,
/// indented for a `crates:` entry, with `extra` appended inside it.
fn crate_release(repo: &str, extra: &str) -> String {
    format!("    release:\n      github:\n        owner: myorg\n        name: {repo}\n{extra}")
}

/// Commit `.anodizer.yaml` and tag the tree `v0.1.0`, so the preflight asks
/// about a release that is due.
fn commit_and_tag(dir: &std::path::Path, yaml: &str) {
    std::fs::write(dir.join(".anodizer.yaml"), yaml).unwrap();
    run_git(dir, &["add", "-A"]);
    run_git(dir, &["commit", "-q", "-m", "release preflight fixture"]);
    run_git(dir, &["tag", RECONCILE_TAG]);
    run_git(
        dir,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/myorg/myapp.git",
        ],
    );
    // The origin names the release repository, so the run lists its tags; a
    // bare copy under `.git` stands in for it (`insteadOf`), holding what the
    // clone holds, so the listing answers offline and changes no base.
    let bare = dir.join(".git").join("origin.git");
    run_git(dir, &["init", "-q", "--bare", bare.to_str().unwrap()]);
    run_git(
        dir,
        &[
            "config",
            &format!("url.{}.insteadOf", bare.display()),
            "https://github.com/myorg/myapp.git",
        ],
    );
    run_git(dir, &["push", "-q", "origin", "HEAD", "--tags"]);
}

/// A one-crate repository whose crate carries `release_block`.
fn single_crate_release_fixture(release_block: &str) -> TempDir {
    single_crate_release_fixture_with("", release_block)
}

/// A one-crate repository with `root` at the top level of its config and
/// `release_block` in its crate.
fn single_crate_release_fixture_with(root: &str, release_block: &str) -> TempDir {
    let tmp = TempDir::new().unwrap();
    bootstrap_minimal_cargo_repo(tmp.path(), RECONCILE_CRATE_NAME);
    commit_and_tag(
        tmp.path(),
        &format!(
            "project_name: {RECONCILE_CRATE_NAME}\n{root}crates:\n  - name: {RECONCILE_CRATE_NAME}\n    path: .\n    tag_template: \"v{{{{ .Version }}}}\"\n{release_block}"
        ),
    );
    tmp
}

/// A two-crate Cargo workspace (`fx-core`, `fx-cli`). `lockstep` gives it a
/// shared `[workspace.package].version`; without it each crate keeps its own
/// version and tags in its own family. `root` is written at the top level and
/// `core` / `cli` inside each crate's entry.
fn two_crate_release_fixture(lockstep: bool, root: &str, core: &str, cli: &str) -> TempDir {
    let tmp = TempDir::new().unwrap();
    let workspace_package = if lockstep {
        "\n[workspace.package]\nversion = \"0.1.0\"\n"
    } else {
        ""
    };
    std::fs::write(
        tmp.path().join("Cargo.toml"),
        format!(
            "[workspace]\nmembers = [\"fx-core\", \"fx-cli\"]\nresolver = \"2\"\n{workspace_package}"
        ),
    )
    .unwrap();
    let version = if lockstep {
        "version.workspace = true"
    } else {
        "version = \"0.1.0\""
    };
    for name in ["fx-core", "fx-cli"] {
        let dir = tmp.path().join(name);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\n{version}\nedition = \"2021\"\n"),
        )
        .unwrap();
        std::fs::write(dir.join("src/lib.rs"), "").unwrap();
    }
    run_git(tmp.path(), &["init", "-q", "-b", "master"]);
    run_git(tmp.path(), &["config", "user.email", "test@test.com"]);
    run_git(tmp.path(), &["config", "user.name", "Test"]);
    commit_and_tag(
        tmp.path(),
        &format!(
            "project_name: fx\n{root}crates:\n  - name: fx-core\n    path: fx-core\n{core}  - name: fx-cli\n    path: fx-cli\n{cli}"
        ),
    );
    tmp
}

/// Run the release half of `anodizer preflight` on the tree at `dir` with
/// `env` set and every ambient forge token and forge override removed.
fn run_forge_preflight(
    dir: &std::path::Path,
    env: &[(&str, String)],
    args: &[&str],
) -> std::process::Output {
    // The fixture's origin is a github.com URL, which the remote-tag check
    // would read.
    let mut cmd =
        anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
            .git_remotes_refused();
    cmd.current_dir(dir)
        .args(["preflight", "--publish-only", "--publishers=github-release"])
        .args(args);
    for var in [
        "ANODIZER_GITHUB_TOKEN",
        "GITHUB_TOKEN",
        "GH_TOKEN",
        "GITLAB_TOKEN",
        "GITEA_TOKEN",
        "CI_JOB_TOKEN",
        "ANODIZER_FORCE_TOKEN",
        "GORELEASER_FORCE_TOKEN",
        "ANODIZER_GITHUB_API_BASE",
    ] {
        cmd.env_remove(var);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd.output().expect("spawn anodizer preflight")
}

/// The whole `--json` report a preflight run printed.
fn json_report(out: &std::process::Output) -> serde_json::Value {
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let json_start = stdout.find('{').unwrap_or_else(|| {
        panic!(
            "no JSON object in stdout: {stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    serde_json::from_str(stdout[json_start..].trim()).expect("valid JSON report")
}

/// Run the github-release preflight of the tree at `dir` against `api`,
/// returning the output and the `--json` report's `publishers` half.
fn run_release_preflight(
    dir: &std::path::Path,
    api: std::net::SocketAddr,
    json: bool,
) -> (std::process::Output, Option<serde_json::Value>) {
    let env = [
        ("GITHUB_TOKEN", "dummy-token-for-preflight-test".to_string()),
        ("ANODIZER_GITHUB_API_BASE", format!("http://{api}")),
    ];
    let out = run_forge_preflight(dir, &env, if json { &["--json"] } else { &[] });
    if !json {
        return (out, None);
    }
    let report = json_report(&out)["publishers"].clone();
    (out, Some(report))
}

fn strings(report: &serde_json::Value, key: &str) -> Vec<String> {
    report[key]
        .as_array()
        .unwrap_or_else(|| panic!("no {key} array in {report}"))
        .iter()
        .map(|v| v.as_str().expect("string").to_string())
        .collect()
}

/// The blocker a token without push access to `myorg/myapp` produces.
fn locked_blocker() -> String {
    "github-release: GitHub token cannot push to myorg/myapp (needs contents:write); \
     the release create / asset upload will fail"
        .to_string()
}

fn assert_blocked(out: &std::process::Output, report: &serde_json::Value) {
    assert!(
        !out.status.success(),
        "a failed release preflight must stop the run; stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(strings(report, "blockers"), vec![locked_blocker()]);
    assert!(
        strings(report, "warnings")
            .iter()
            .all(|w| !w.contains("fail_on_error")),
        "{report}"
    );
}

fn assert_warned(out: &std::process::Output, report: &serde_json::Value) {
    assert!(
        out.status.success(),
        "fail_on_error: false must let the run continue; stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(strings(report, "blockers").is_empty(), "{report}");
    assert_eq!(
        strings(report, "warnings"),
        vec![format!("{}{RELEASE_PREFLIGHT_CONTINUES}", locked_blocker())]
    );
}

/// With no `release.preflight` block, a token that cannot push to the
/// release repository stops the run with the blocker it has always printed.
#[test]
fn release_preflight_failure_stops_the_run_by_default() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let tmp = single_crate_release_fixture(&crate_release("myapp", ""));
    let (out, report) = run_release_preflight(tmp.path(), push_access_api(), true);
    assert_blocked(&out, &report.unwrap());
}

#[test]
fn release_preflight_failure_stops_the_run_when_fail_on_error_is_true() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let tmp = single_crate_release_fixture(&crate_release(
        "myapp",
        "      preflight:\n        fail_on_error: true\n",
    ));
    let (out, report) = run_release_preflight(tmp.path(), push_access_api(), true);
    assert_blocked(&out, &report.unwrap());
}

/// `fail_on_error: false` reports the same failure as a warning, says the run
/// continues, and exits zero.
#[test]
fn release_preflight_failure_only_warns_when_fail_on_error_is_false() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let tmp = single_crate_release_fixture(&crate_release(
        "myapp",
        "      preflight:\n        fail_on_error: false\n",
    ));
    let (out, report) = run_release_preflight(tmp.path(), push_access_api(), true);
    assert_warned(&out, &report.unwrap());
}

/// The `text` blocks of the "Release preflight" section of the GitHub
/// release docs, one `Vec` of lines per block.
fn release_preflight_docs_blocks() -> Vec<Vec<String>> {
    let page = anodizer_core::test_helpers::docs_pages::read_docs_page("publish/github.md");
    let start = page
        .find("## Release preflight")
        .expect("Release preflight section");
    let rest = &page[start..];
    let section = &rest[..rest[3..].find("\n## ").map_or(rest.len(), |i| i + 3)];
    anodizer_core::test_helpers::docs_pages::fenced_blocks(section)
        .into_iter()
        .filter(|block| block.info == "text")
        .map(|block| block.body.lines().map(str::to_string).collect())
        .collect()
}

/// The two runs the docs quote print exactly the quoted lines: the default
/// stops with the blocker, `fail_on_error: false` prints it as a warning.
#[test]
fn the_lines_quoted_in_the_release_preflight_docs_are_what_the_preflight_prints() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let blocks = release_preflight_docs_blocks();
    assert_eq!(blocks.len(), 2, "{blocks:?}");
    let api = push_access_api();
    for (extra, block, succeeds) in [
        ("", &blocks[0], false),
        (
            "      preflight:\n        fail_on_error: false\n",
            &blocks[1],
            true,
        ),
    ] {
        let tmp = single_crate_release_fixture(&crate_release("myapp", extra));
        let (out, _) = run_release_preflight(tmp.path(), api, false);
        let printed = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.status.success(), succeeds, "{printed}");
        let lines: Vec<String> = printed
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(str::to_string)
            .collect();
        assert_eq!(&lines, block, "docs block disagrees with the run");
    }
}

/// A template value is rendered: on a tagged release run `{{ IsSnapshot }}`
/// is false and `{{ not IsNightly }}` is true.
#[test]
fn release_preflight_fail_on_error_renders_a_template() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let tmp = single_crate_release_fixture(&crate_release(
        "myapp",
        "      preflight:\n        fail_on_error: \"{{ IsSnapshot }}\"\n",
    ));
    let api = push_access_api();
    let (out, report) = run_release_preflight(tmp.path(), api, true);
    assert_warned(&out, &report.unwrap());

    let tmp = single_crate_release_fixture(&crate_release(
        "myapp",
        "      preflight:\n        fail_on_error: \"{{ not IsNightly }}\"\n",
    ));
    let (out, report) = run_release_preflight(tmp.path(), api, true);
    assert_blocked(&out, &report.unwrap());
}

/// In a lockstep workspace the top-level `release.preflight` reaches every
/// crate's `release:` block.
#[test]
fn root_release_preflight_reaches_every_crate_of_a_lockstep_workspace() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let tmp = two_crate_release_fixture(
        true,
        "release:\n  preflight:\n    fail_on_error: false\n",
        &crate_release("myapp", ""),
        &crate_release("myapp", ""),
    );
    let (out, report) = run_release_preflight(tmp.path(), push_access_api(), true);
    assert_warned(&out, &report.unwrap());
}

/// In a per-crate workspace a crate's own `release.preflight` wins over the
/// top-level one, and decides only for that crate.
#[test]
fn a_crate_release_preflight_decides_for_that_crate_in_a_per_crate_workspace() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let root = "release:\n  preflight:\n    fail_on_error: true\n";
    let lenient = crate_release("myapp", "      preflight:\n        fail_on_error: false\n");
    let api = push_access_api();

    let tmp = two_crate_release_fixture(false, root, &lenient, &crate_release("open", ""));
    let (out, report) = run_release_preflight(tmp.path(), api, true);
    assert_warned(&out, &report.unwrap());

    let tmp = two_crate_release_fixture(false, root, &lenient, &crate_release("myapp", ""));
    let (out, report) = run_release_preflight(tmp.path(), api, true);
    assert_blocked(&out, &report.unwrap());
}

const LENIENT: &str = "      preflight:\n        fail_on_error: false\n";

/// `fail_on_error: <value>` inside a crate's `release:` block.
fn crate_fail_on_error(value: &str) -> String {
    format!("      preflight:\n        fail_on_error: {value}\n")
}

/// The top-level `release.preflight.fail_on_error: <value>`.
fn root_fail_on_error(value: &str) -> String {
    format!("release:\n  preflight:\n    fail_on_error: {value}\n")
}

/// The one blocker of a run whose release preflight stopped it.
fn single_blocker(out: &std::process::Output, report: &serde_json::Value) -> String {
    assert!(
        !out.status.success(),
        "the run must stop; stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let blockers = strings(report, "blockers");
    assert_eq!(blockers.len(), 1, "{report}");
    blockers[0].clone()
}

const NOT_A_BOOL: &str = "github-release: release.preflight.fail_on_error rendered \"maybe\", \
                          which is not true, false, 1 or 0";

/// A template that cannot render stops the run naming the field, even when
/// the check it decides on passes.
#[test]
fn a_fail_on_error_template_that_cannot_render_stops_the_run() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let tmp =
        single_crate_release_fixture(&crate_release("open", &crate_fail_on_error("\"{{ nope\"")));
    let (out, report) = run_release_preflight(tmp.path(), push_access_api(), true);
    let blocker = single_blocker(&out, &report.unwrap());
    assert!(
        blocker.starts_with(
            "github-release: release.preflight.fail_on_error: template render failed:"
        ),
        "{blocker}"
    );
}

/// A value that renders to something other than a boolean spelling stops
/// the run naming the field and the value.
#[test]
fn a_fail_on_error_that_renders_a_non_boolean_stops_the_run() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let tmp = single_crate_release_fixture(&crate_release("open", &crate_fail_on_error("maybe")));
    let (out, report) = run_release_preflight(tmp.path(), push_access_api(), true);
    assert_eq!(single_blocker(&out, &report.unwrap()), NOT_A_BOOL);
}

/// A template that renders nothing (here an unset variable) is not `false`.
#[test]
fn a_fail_on_error_that_renders_empty_stops_the_run() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let tmp = single_crate_release_fixture(&crate_release(
        "open",
        &crate_fail_on_error("\"{{ Env.ANODIZER_FAIL_ON_ERROR_FIXTURE_UNSET }}\""),
    ));
    let (out, report) = run_release_preflight(tmp.path(), push_access_api(), true);
    assert_eq!(
        single_blocker(&out, &report.unwrap()),
        "github-release: release.preflight.fail_on_error rendered \"\", which is not true, \
         false, 1 or 0"
    );
}

/// An unreadable value and a failed check are both reported.
#[test]
fn an_unreadable_fail_on_error_does_not_hide_the_failed_check() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let tmp = single_crate_release_fixture(&crate_release("myapp", &crate_fail_on_error("maybe")));
    let (out, report) = run_release_preflight(tmp.path(), push_access_api(), true);
    let locked = locked_blocker();
    let locked = locked.strip_prefix("github-release: ").unwrap();
    assert_eq!(
        single_blocker(&out, &report.unwrap()),
        format!("{NOT_A_BOOL}; the check it decides on reported: {locked}")
    );
}

/// A crate's empty value is no value: the top-level one decides.
#[test]
fn an_empty_crate_fail_on_error_falls_back_to_the_top_level_value() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let tmp = single_crate_release_fixture_with(
        &root_fail_on_error("false"),
        &crate_release("myapp", &crate_fail_on_error("\"\"")),
    );
    let (out, report) = run_release_preflight(tmp.path(), push_access_api(), true);
    assert_warned(&out, &report.unwrap());
}

/// An empty top-level value is unset too, so with no crate value the
/// default `true` applies and the failed check stops the run.
#[test]
fn an_empty_top_level_fail_on_error_falls_back_to_the_default() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let tmp =
        single_crate_release_fixture_with(&root_fail_on_error("\"\""), &crate_release("myapp", ""));
    let (out, report) = run_release_preflight(tmp.path(), push_access_api(), true);
    assert_blocked(&out, &report.unwrap());
}

#[test]
fn a_crate_fail_on_error_true_wins_over_a_top_level_false() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let tmp = single_crate_release_fixture_with(
        &root_fail_on_error("false"),
        &crate_release("myapp", &crate_fail_on_error("true")),
    );
    let (out, report) = run_release_preflight(tmp.path(), push_access_api(), true);
    assert_blocked(&out, &report.unwrap());
}

#[test]
fn a_top_level_fail_on_error_false_reaches_every_crate_of_a_per_crate_workspace() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let tmp = two_crate_release_fixture(
        false,
        &root_fail_on_error("false"),
        &crate_release("myapp", ""),
        &crate_release("myapp", ""),
    );
    let (out, report) = run_release_preflight(tmp.path(), push_access_api(), true);
    assert_warned(&out, &report.unwrap());
}

/// In a lockstep workspace a crate's own `true` stops the run though the
/// top-level value is `false`.
#[test]
fn a_crate_fail_on_error_overrides_the_top_level_value_in_a_lockstep_workspace() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let tmp = two_crate_release_fixture(
        true,
        &root_fail_on_error("false"),
        &crate_release("myapp", &crate_fail_on_error("true")),
        &crate_release("myapp", ""),
    );
    let (out, report) = run_release_preflight(tmp.path(), push_access_api(), true);
    assert_blocked(&out, &report.unwrap());
}

/// Two crates releasing to one repository cost one push probe and one
/// existing-release probe.
#[test]
fn crates_sharing_a_release_repository_share_one_probe() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let (api, log) = push_access_api_logged();
    let tmp = two_crate_release_fixture(
        true,
        "",
        &crate_release("open", ""),
        &crate_release("open", ""),
    );
    let (out, report) = run_release_preflight(tmp.path(), api, true);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report = report.unwrap();
    assert!(strings(&report, "blockers").is_empty(), "{report}");
    assert_eq!(requests_for(&log, "/repos/myorg/open"), 1);
    assert_eq!(
        requests_for(&log, "/repos/myorg/open/releases/tags/v0.1.0"),
        1
    );
}

/// The warning reaches stderr in human mode, and neither `--quiet` nor
/// `--json` prints it there; `--json` carries it in the report.
#[test]
fn quiet_and_json_keep_the_release_preflight_warning_off_stderr() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let tmp = single_crate_release_fixture(&crate_release("myapp", LENIENT));
    let api = push_access_api();
    let env = [
        ("GITHUB_TOKEN", "dummy-token-for-preflight-test".to_string()),
        ("ANODIZER_GITHUB_API_BASE", format!("http://{api}")),
    ];
    let stderr = |out: &std::process::Output| String::from_utf8_lossy(&out.stderr).to_string();

    let human = run_forge_preflight(tmp.path(), &env, &[]);
    assert!(human.status.success(), "{}", stderr(&human));
    assert!(
        stderr(&human).contains(RELEASE_PREFLIGHT_CONTINUES),
        "{}",
        stderr(&human)
    );

    let quiet = run_forge_preflight(tmp.path(), &env, &["--quiet"]);
    assert!(quiet.status.success(), "{}", stderr(&quiet));
    assert!(
        !stderr(&quiet).contains(RELEASE_PREFLIGHT_CONTINUES),
        "{}",
        stderr(&quiet)
    );

    let json = run_forge_preflight(tmp.path(), &env, &["--json"]);
    assert!(json.status.success(), "{}", stderr(&json));
    assert!(
        !stderr(&json).contains(RELEASE_PREFLIGHT_CONTINUES),
        "{}",
        stderr(&json)
    );
    assert_warned(&json, &json_report(&json)["publishers"]);
}

/// A GitHub release that already exists at the tag and is immutable stops
/// the run by default and only warns with `false`; a mutable one passes.
#[test]
fn an_immutable_github_release_at_the_tag_fails_the_release_preflight() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let push = r#"{"permissions":{"push":true}}"#.to_string();
    let (api, log) = json_api(vec![
        ("/repos/myorg/locked", push.clone()),
        (
            "/repos/myorg/locked/releases/tags/v0.1.0",
            r#"{"tag_name":"v0.1.0","immutable":true}"#.to_string(),
        ),
        ("/repos/myorg/open", push),
        (
            "/repos/myorg/open/releases/tags/v0.1.0",
            r#"{"tag_name":"v0.1.0","immutable":false}"#.to_string(),
        ),
    ]);
    let immutable = "github-release: release v0.1.0 in myorg/locked already exists and is \
                     immutable, so it cannot be updated";

    let tmp = single_crate_release_fixture(&crate_release("locked", ""));
    let (out, report) = run_release_preflight(tmp.path(), api, true);
    assert_eq!(single_blocker(&out, &report.unwrap()), immutable);

    let tmp = single_crate_release_fixture(&crate_release("locked", LENIENT));
    let (out, report) = run_release_preflight(tmp.path(), api, true);
    let report = report.unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(strings(&report, "blockers").is_empty(), "{report}");
    assert_eq!(
        strings(&report, "warnings"),
        vec![format!("{immutable}{RELEASE_PREFLIGHT_CONTINUES}")]
    );

    let tmp = single_crate_release_fixture(&crate_release("open", ""));
    let (out, report) = run_release_preflight(tmp.path(), api, true);
    let report = report.unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(strings(&report, "blockers").is_empty(), "{report}");
    assert!(strings(&report, "warnings").is_empty(), "{report}");
    assert_eq!(
        requests_for(&log, "/repos/myorg/open/releases/tags/v0.1.0"),
        1
    );
}

/// A crate releasing to `myorg/<repo>` on `forge` (`gitlab` or `gitea`).
fn forge_release(forge: &str, repo: &str, extra: &str) -> String {
    format!("    release:\n      {forge}:\n        owner: myorg\n        name: {repo}\n{extra}")
}

/// Drive one forge's release preflight through the three outcomes: a token
/// without access blocks by default, warns with `false`, and a token with
/// access passes. Each request carries the auth header `header` = `value`.
fn assert_forge_release_preflight(
    forge: &str,
    root: &str,
    env: &[(&str, String)],
    denied: &str,
    auth: (&str, &str),
    log: &RequestLogs,
) {
    let run = |repo: &str, extra: &str| {
        let tmp = single_crate_release_fixture_with(root, &forge_release(forge, repo, extra));
        let out = run_forge_preflight(tmp.path(), env, &["--json"]);
        let report = json_report(&out)["publishers"].clone();
        (out, report)
    };

    let (out, report) = run("myapp", "");
    assert_eq!(single_blocker(&out, &report), denied);

    let (out, report) = run("myapp", LENIENT);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(strings(&report, "blockers").is_empty(), "{report}");
    assert_eq!(
        strings(&report, "warnings"),
        vec![format!("{denied}{RELEASE_PREFLIGHT_CONTINUES}")]
    );

    let (out, report) = run("open", "");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(strings(&report, "blockers").is_empty(), "{report}");
    assert!(strings(&report, "warnings").is_empty(), "{report}");

    let log = log.lock().unwrap();
    assert_eq!(log.len(), 3, "{log:?}");
    assert!(
        log.iter().all(|r| r.header(auth.0) == Some(auth.1)
            && r.header("accept") == Some("application/json")
            && r.header("x-github-api-version").is_none()),
        "{log:?}"
    );
}

/// GitLab: Developer access (30) or higher on the project, the higher of
/// the project and group access counting.
#[test]
fn a_gitlab_release_preflight_needs_developer_access() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let (api, log) = json_api(vec![
        (
            "/api/v4/projects/myorg%2Fmyapp",
            r#"{"permissions":{"project_access":{"access_level":20},"group_access":null}}"#
                .to_string(),
        ),
        (
            "/api/v4/projects/myorg%2Fopen",
            r#"{"permissions":{"project_access":{"access_level":20},"group_access":{"access_level":30}}}"#
                .to_string(),
        ),
    ]);
    assert_forge_release_preflight(
        "gitlab",
        &format!("gitlab_urls:\n  api: http://{api}/api/v4\n"),
        &[("GITLAB_TOKEN", "dummy-gitlab-token".to_string())],
        "release: GitLab token does not have developer or higher permissions for myorg/myapp; \
         cannot create the release",
        ("PRIVATE-TOKEN", "dummy-gitlab-token"),
        &log,
    );
}

/// Gitea: push permission on the repository.
#[test]
fn a_gitea_release_preflight_needs_push_permission() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let (api, log) = json_api(vec![
        (
            "/api/v1/repos/myorg/myapp",
            r#"{"permissions":{"push":false}}"#.to_string(),
        ),
        (
            "/api/v1/repos/myorg/open",
            r#"{"permissions":{"push":true}}"#.to_string(),
        ),
    ]);
    assert_forge_release_preflight(
        "gitea",
        &format!("gitea_urls:\n  api: http://{api}\n"),
        &[("GITEA_TOKEN", "dummy-gitea-token".to_string())],
        "release: Gitea token does not have push permission for myorg/myapp; cannot create the \
         release",
        ("Authorization", "token dummy-gitea-token"),
        &log,
    );
}

/// An API answering every GET of `path` with the raw HTTP `response`.
fn raw_api(path: &'static str, response: &str) -> (std::net::SocketAddr, RequestLogs) {
    use anodizer_core::test_helpers::scripted_responder::{
        ScriptedRoute, spawn_scripted_responder,
    };
    spawn_scripted_responder(vec![ScriptedRoute {
        method: "GET",
        path_pattern: path,
        response: Box::leak(response.to_string().into_boxed_str()),
        times: None,
    }])
}

/// GitLab's and Gitea's `(forge, api path of myorg/myapp, the config line
/// naming the API at {api}, token env var, the subject the preflight names)`.
const FORGES: [(&str, &str, &str, &str, &str); 2] = [
    (
        "gitlab",
        "/api/v4/projects/myorg%2Fmyapp",
        "gitlab_urls:\n  api: http://{api}/api/v4\n",
        "GITLAB_TOKEN",
        "GitLab project myorg/myapp",
    ),
    (
        "gitea",
        "/api/v1/repos/myorg/myapp",
        "gitea_urls:\n  api: http://{api}\n",
        "GITEA_TOKEN",
        "Gitea repository myorg/myapp",
    ),
];

/// Run the GitLab or Gitea release preflight of `myorg/myapp` against an
/// API answering `response`, with `root` at the top of the config.
fn run_forge_response(
    forge: (&str, &'static str, &str, &str, &str),
    response: &str,
    root: &str,
    args: &[&str],
) -> std::process::Output {
    let (name, path, urls, token_var, _) = forge;
    let (api, _log) = raw_api(path, response);
    let root = format!("{}{root}", urls.replace("{api}", &api.to_string()));
    let tmp = single_crate_release_fixture_with(&root, &forge_release(name, "myapp", ""));
    run_forge_preflight(tmp.path(), &[(token_var, "dummy-token".to_string())], args)
}

/// GitLab throttles a request with a 429 carrying `Retry-After` and the
/// `RateLimit-*` headers; a 429 from Gitea (or a proxy in front of it) is a
/// rate limit too. The check cannot reach a verdict, so it warns, and strict
/// preflight makes it a blocker.
#[test]
fn a_forge_rate_limit_warns_and_strict_preflight_makes_it_a_blocker() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let [gitlab, gitea] = FORGES;
    let throttled = [
        (
            gitlab,
            "RateLimit-Name: throttle_authenticated_api\r\nRateLimit-Remaining: 0\r\n\
             Retry-After: 30\r\n",
        ),
        (gitea, ""),
    ];
    for (forge, headers) in throttled {
        let response =
            format!("HTTP/1.1 429 Too Many Requests\r\n{headers}Content-Length: 0\r\n\r\n");
        let expected = format!(
            "release: API rate-limited while probing {}; verify the token manually",
            forge.4
        );

        let out = run_forge_response(forge, &response, "", &["--json"]);
        let report = json_report(&out)["publishers"].clone();
        assert!(
            out.status.success(),
            "{}: {}",
            forge.0,
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(strings(&report, "blockers").is_empty(), "{report}");
        assert_eq!(strings(&report, "warnings"), vec![expected.clone()]);

        let out = run_forge_response(
            forge,
            &response,
            "preflight:\n  strict: true\n",
            &["--json"],
        );
        let report = json_report(&out)["publishers"].clone();
        assert_eq!(single_blocker(&out, &report), expected, "{}", forge.0);
    }
}

/// Neither forge throttles with a 401 or 403 (GitLab sends a 429, Gitea
/// sheds load with a 503), so either status is a refused token even when it
/// carries `RateLimit-Remaining: 0` or `Retry-After`.
#[test]
fn a_forge_401_or_403_is_a_refused_token_whatever_its_headers() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let [gitlab, gitea] = FORGES;
    for (forge, status, header) in [
        (gitlab, "403 Forbidden", "RateLimit-Remaining: 0\r\n"),
        (gitlab, "401 Unauthorized", "Retry-After: 30\r\n"),
        (gitea, "403 Forbidden", "Retry-After: 30\r\n"),
    ] {
        let response = format!("HTTP/1.1 {status}\r\n{header}Content-Length: 0\r\n\r\n");
        let out = run_forge_response(forge, &response, "", &["--json"]);
        let report = json_report(&out)["publishers"].clone();
        assert_eq!(
            single_blocker(&out, &report),
            format!(
                "release: {} not found or the token lacks access; cannot create the release",
                forge.4
            ),
            "{} {status}",
            forge.0
        );
    }
}

/// A retried GitLab or Gitea request names its own forge in the retry line.
#[test]
fn a_retried_forge_probe_names_its_forge() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let [gitlab, gitea] = FORGES;
    for (forge, label) in [
        (gitlab, "gitlab project probe"),
        (gitea, "gitea repo probe"),
    ] {
        let out = run_forge_response(
            forge,
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n",
            "",
            &[],
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{stderr}");
        assert!(
            stderr.contains(&format!("{label} attempt 1/3 failed")),
            "{stderr}"
        );
        assert!(!stderr.contains("github"), "{stderr}");
    }
}

/// A CI job token cannot read `GET /projects/:id`, so on a job-token run the
/// GitLab access check is skipped without asking, and the default output
/// says so once per project however many crates release there.
#[test]
fn a_gitlab_job_token_run_skips_the_access_check() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let (api, log) = json_api(vec![(
        "/api/v4/projects/myorg%2Fmyapp",
        r#"{"permissions":{"project_access":{"access_level":20},"group_access":null}}"#.to_string(),
    )]);
    let release = forge_release("gitlab", "myapp", "");
    let tmp = two_crate_release_fixture(
        true,
        &format!("gitlab_urls:\n  api: http://{api}/api/v4\n  use_job_token: true\n"),
        &release,
        &release,
    );
    let env = [
        ("GITLAB_TOKEN", "job-token".to_string()),
        ("CI_JOB_TOKEN", "job-token".to_string()),
    ];

    let out = run_forge_preflight(tmp.path(), &env, &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(
        stderr
            .matches(
                "skipped the GitLab access check for myorg/myapp: a CI job token cannot read \
                 the project"
            )
            .count(),
        1,
        "{stderr}"
    );

    let out = run_forge_preflight(tmp.path(), &env, &["--json"]);
    let report = json_report(&out)["publishers"].clone();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(strings(&report, "blockers").is_empty(), "{report}");
    assert!(strings(&report, "warnings").is_empty(), "{report}");
    assert_eq!(requests_for(&log, "/api/v4/projects/myorg%2Fmyapp"), 0);
}

/// A missing token is a failed release preflight check on every forge: a
/// blocker by default and a warning with `false`. The token is also an
/// environment requirement, so both runs stop at the environment check,
/// which names the forge's variable.
#[test]
fn a_missing_token_goes_through_fail_on_error_and_stops_at_the_environment_check() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let cases = [
        (
            "github",
            "github-release: no GitHub token resolved",
            "none of the 3 env vars [ANODIZER_GITHUB_TOKEN, GITHUB_TOKEN, GH_TOKEN]",
        ),
        (
            "gitlab",
            "release: no GitLab token available (set GITLAB_TOKEN, pass --token, or write the \
             token to ~/.config/anodizer/gitlab_token); cannot create the release in \
             myorg/myapp",
            "1 env var missing or empty: GITLAB_TOKEN",
        ),
        (
            "gitea",
            "release: no Gitea token available (set GITEA_TOKEN, pass --token, or write the \
             token to ~/.config/anodizer/gitea_token); cannot create the release in \
             myorg/myapp",
            "1 env var missing or empty: GITEA_TOKEN",
        ),
    ];
    for (forge, missing, env_failure) in cases {
        let env = [("ANODIZER_FORCE_TOKEN", forge.to_string())];
        for lenient in [false, true] {
            let tmp = single_crate_release_fixture(&forge_release(
                forge,
                "myapp",
                if lenient { LENIENT } else { "" },
            ));
            let out = run_forge_preflight(tmp.path(), &env, &["--json"]);
            let report = json_report(&out);
            assert!(!out.status.success(), "{forge}: {report}");
            assert!(
                report["failures"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|f| f.to_string().contains(env_failure)),
                "{forge}: {report}"
            );
            let publishers = &report["publishers"];
            let (blockers, warnings) = (
                strings(publishers, "blockers"),
                strings(publishers, "warnings"),
            );
            if lenient {
                assert!(blockers.is_empty(), "{forge}: {report}");
                // github-release also warns that its rollback scope is
                // unavailable without a token; that line is not this check's.
                let ours: Vec<&String> =
                    warnings.iter().filter(|w| w.starts_with(missing)).collect();
                assert_eq!(ours.len(), 1, "{forge}: {report}");
                assert!(
                    ours[0].ends_with(RELEASE_PREFLIGHT_CONTINUES),
                    "{forge}: {report}"
                );
            } else {
                assert_eq!(blockers.len(), 1, "{forge}: {report}");
                assert!(blockers[0].starts_with(missing), "{forge}: {report}");
                assert!(
                    warnings.iter().all(|w| !w.contains("fail_on_error")),
                    "{forge}: {report}"
                );
            }
        }
    }
}

/// `(forge, the config line naming the API at {api}, the probed path of
/// myorg/open with the body granting release access, the token variables
/// the forge reads, the header the token travels in, the scheme before it)`.
const RUN_TOKEN_FORGES: [(&str, &str, &str, &str, &str, &str, &str); 3] = [
    (
        "github",
        "github_urls:\n  api: http://{api}/\n",
        "/repos/myorg/open",
        r#"{"permissions":{"push":true}}"#,
        "GITHUB_TOKEN",
        "authorization",
        "Bearer ",
    ),
    (
        "gitlab",
        "gitlab_urls:\n  api: http://{api}/api/v4\n",
        "/api/v4/projects/myorg%2Fopen",
        r#"{"permissions":{"project_access":{"access_level":30},"group_access":null}}"#,
        "GITLAB_TOKEN",
        "private-token",
        "",
    ),
    (
        "gitea",
        "gitea_urls:\n  api: http://{api}\n",
        "/api/v1/repos/myorg/open",
        r#"{"permissions":{"push":true}}"#,
        "GITEA_TOKEN",
        "authorization",
        "token ",
    ),
];

/// Run the release preflight of a crate releasing to `myorg/open` on
/// `forge`, with `home` as `HOME`, `root` at the top of the config and
/// `env` set, against an API that grants release access. Returns the
/// output and the tokens the API was sent, a token repeated by consecutive
/// requests listed once.
fn run_token_preflight(
    forge: (&str, &str, &str, &str, &str, &str, &str),
    home: &std::path::Path,
    root: &str,
    env: &[(&str, String)],
) -> (std::process::Output, Vec<String>) {
    run_token_preflight_with(forge, home, root, env, &[])
}

/// [`run_token_preflight`] with `args` added to the command line.
fn run_token_preflight_with(
    forge: (&str, &str, &str, &str, &str, &str, &str),
    home: &std::path::Path,
    root: &str,
    env: &[(&str, String)],
    args: &[&str],
) -> (std::process::Output, Vec<String>) {
    let (name, urls, path, body, _, header, scheme) = forge;
    let (api, log) = json_api(vec![(
        Box::leak(path.to_string().into_boxed_str()),
        body.to_string(),
    )]);
    let root = format!("{}{root}", urls.replace("{api}", &api.to_string()));
    let tmp = single_crate_release_fixture_with(&root, &forge_release(name, "open", ""));
    let mut env = env.to_vec();
    env.push(("HOME", home.to_string_lossy().to_string()));
    let mut args = args.to_vec();
    args.push("--json");
    let out = run_forge_preflight(tmp.path(), &env, &args);
    let mut sent: Vec<String> = log
        .lock()
        .unwrap()
        .iter()
        .filter_map(|r| r.header(header))
        .map(|v| v.strip_prefix(scheme).unwrap_or(v).to_string())
        .collect();
    sent.dedup();
    (out, sent)
}

/// A token held only in the forge's default token file, or only in a token
/// line of a listed env file for the forge the run releases to, is the run
/// token on GitHub, GitLab and Gitea, and a variable set beside the file is
/// read first.
#[test]
fn a_token_held_only_in_a_file_is_the_run_token_on_every_forge() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    for forge in RUN_TOKEN_FORGES {
        let (name, .., var, _, _) = forge;
        let home = TempDir::new().unwrap();
        let file = home.path().join(format!(".config/anodizer/{name}_token"));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, format!("{name}_from_file\n")).unwrap();
        let (out, sent) = run_token_preflight(forge, home.path(), "", &[]);
        assert_eq!(
            sent,
            vec![format!("{name}_from_file")],
            "{name}: the token file is the run token: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let (out, sent) =
            run_token_preflight(forge, home.path(), "", &[(var, format!("{name}_from_env"))]);
        assert_eq!(
            sent,
            vec![format!("{name}_from_env")],
            "{name}: {var} is read before the token file: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let bare = TempDir::new().unwrap();
        let dotenv = bare.path().join(".env.x");
        std::fs::write(&dotenv, format!("{var}={name}_from_dotenv\n")).unwrap();
        // An env-file line never picks the forge, and the fixture's
        // github.com remote fills a `github:` block beside the forge's own,
        // so `force_token` names the forge whose line is read.
        let listed = format!(
            "force_token: {name}\nenv_files:\n  - {}\n",
            dotenv.display()
        );
        let (out, sent) = run_token_preflight(forge, bare.path(), &listed, &[]);
        assert_eq!(
            sent,
            vec![format!("{name}_from_dotenv")],
            "{name}: a {var} line in a listed env file is the run token: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let (out, sent) = run_token_preflight(
            forge,
            bare.path(),
            &listed,
            &[(var, format!("{name}_from_env"))],
        );
        assert_eq!(
            sent,
            vec![format!("{name}_from_env")],
            "{name}: {var} is read before the env file: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// With no token anywhere, the release preflight names the token file the
/// config reads: the configured path, or the env files of the list form.
#[test]
fn a_missing_token_names_the_file_the_config_reads() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let home = TempDir::new().unwrap();
    let default_file = home.path().join(".config/anodizer/github_token");
    std::fs::create_dir_all(default_file.parent().unwrap()).unwrap();
    std::fs::write(&default_file, "ghp_unread\n").unwrap();
    let github = RUN_TOKEN_FORGES[0];
    let ladder = "set ANODIZER_GITHUB_TOKEN or GITHUB_TOKEN or GH_TOKEN, pass --token, or";
    for (root, clause) in [
        (
            "env_files:\n  github_token: ~/custom/gh.txt\n".to_string(),
            "write the token to ~/custom/gh.txt".to_string(),
        ),
        (
            "env_files:\n  - .env.x\n".to_string(),
            "put a GITHUB_TOKEN line in one of the env files: .env.x".to_string(),
        ),
    ] {
        let (out, sent) = run_token_preflight(github, home.path(), &root, &[]);
        assert!(sent.is_empty(), "no token reaches the API: {sent:?}");
        let report = json_report(&out)["publishers"].clone();
        assert_eq!(
            strings(&report, "blockers"),
            vec![format!(
                "github-release: no GitHub token resolved ({ladder} {clause}); cannot create the \
                 release in myorg/open"
            )],
            "{root}"
        );
    }
}

/// A token line in a listed env file is read only for the forge the run has
/// already chosen. A `GITLAB_TOKEN` line beside a config whose only release
/// block is `release.github:` leaves the run on GitHub, with or without
/// `--token`.
#[test]
fn an_env_file_token_line_for_another_forge_does_not_move_the_release() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let home = TempDir::new().unwrap();
    let dotenv = home.path().join(".env.gl");
    std::fs::write(&dotenv, "GITLAB_TOKEN=glpat_dotenv\n").unwrap();
    let listed = format!("env_files:\n  - {}\n", dotenv.display());
    let github = RUN_TOKEN_FORGES[0];
    let (out, sent) =
        run_token_preflight_with(github, home.path(), &listed, &[], &["--token", "ghp_flag"]);
    assert_eq!(
        sent,
        vec!["ghp_flag".to_string()],
        "the GitHub API gets the --token value: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{}", json_report(&out));

    let (out, sent) = run_token_preflight(github, home.path(), &listed, &[]);
    assert!(sent.is_empty(), "no token reaches the API: {sent:?}");
    let blockers = strings(&json_report(&out)["publishers"], "blockers");
    assert_eq!(blockers.len(), 1, "{blockers:?}");
    assert!(
        blockers[0].starts_with("github-release: no GitHub token resolved"),
        "{blockers:?}"
    );
}

/// The multiple-token check reads real variables only, so a token line in a
/// listed env file never counts as a second forge token: not beside another
/// forge's variable, and not beside another line when `--token` is passed.
#[test]
fn an_env_file_token_line_is_never_a_second_forge_token() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let [github, gitlab, _] = RUN_TOKEN_FORGES;
    let cases = [
        (
            gitlab,
            "GITHUB_TOKEN=ghp_dotenv\n",
            Some(("GITLAB_TOKEN", "glpat_env")),
            None,
            "glpat_env",
        ),
        (
            github,
            "GITLAB_TOKEN=glpat_dotenv\n",
            Some(("GITHUB_TOKEN", "ghp_var")),
            None,
            "ghp_var",
        ),
        (
            github,
            "GITHUB_TOKEN=ghp_dotenv\nGITLAB_TOKEN=glpat_dotenv\n",
            None,
            Some("ghp_flag"),
            "ghp_flag",
        ),
    ];
    for (forge, body, var, cli_token, token) in cases {
        let env: Vec<(&str, String)> = var.map(|(k, v)| (k, v.to_string())).into_iter().collect();
        let args: Vec<&str> = cli_token.map(|t| vec!["--token", t]).unwrap_or_default();
        let home = TempDir::new().unwrap();
        let dotenv = home.path().join(".env.x");
        std::fs::write(&dotenv, body).unwrap();
        let listed = format!("env_files:\n  - {}\n", dotenv.display());
        let (out, sent) = run_token_preflight_with(forge, home.path(), &listed, &env, &args);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains("multiple SCM tokens"),
            "{body:?} {env:?}: {stderr}"
        );
        assert_eq!(sent, vec![token.to_string()], "{body:?} {env:?}: {stderr}");
        assert!(out.status.success(), "{body:?} {env:?}: {stderr}");
    }
}

/// A cask in a repository whose crates tag separately and build no macOS
/// target has nothing to pack, so no pass of a release publishes it.
/// `check config`, `preflight` and `release` each refuse it with the same
/// line, `release` before any stage runs.
#[test]
fn an_entry_no_crate_can_own_is_refused_by_check_config_preflight_and_release_alike() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let tmp = TempDir::new().unwrap();
    bootstrap_minimal_cargo_repo(tmp.path(), FIXTURE_CRATE_NAME);
    std::fs::write(
        tmp.path().join(".anodizer.yaml"),
        "project_name: demo\ncrates:\n  - name: core\n    path: .\n    tag_template: \"core-v{{ .Version }}\"\n    builds:\n      - binary: core\n        targets: [x86_64-unknown-linux-gnu]\n  - name: app\n    path: .\n    tag_template: \"app-v{{ .Version }}\"\n    builds:\n      - binary: app\n        targets: [x86_64-unknown-linux-gnu]\nhomebrew_casks:\n  - name: demo\n",
    )
    .unwrap();
    let line = "homebrew_casks[0] (demo) packs no crate's macOS downloads: no crate of the repository has a build that produces them, so no pass of a release publishes it; set its ids: to the crate whose macOS downloads it packs";
    let page =
        anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/release-resilience.md");
    assert!(
        anodizer_core::test_helpers::docs_pages::fenced_blocks(&page)
            .iter()
            .any(|b| b.language() == "text" && b.body.lines().any(|l| l == line)),
        "release-resilience.md quotes the refusal the binary prints: {line}"
    );
    for args in [
        &["check", "config"][..],
        &["preflight"][..],
        &["release", "--dry-run", "--all"][..],
    ] {
        let out =
            anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
                .current_dir(tmp.path())
                .args(args)
                .output()
                .expect("spawn anodizer");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!out.status.success(), "{args:?}: {combined}");
        assert!(combined.contains(line), "{args:?}: {combined}");
        if args[0] == "release" {
            assert!(!combined.contains("building"), "{args:?}: {combined}");
            assert!(!tmp.path().join("dist").exists(), "{args:?}");
        }
    }
}

/// A lockstep workspace whose `tools-v` family already holds a tag above the
/// version the shared bump plans is stopped by the standalone preflight with
/// the line `anodizer tag` refuses it with, before any probe: the plan it
/// would seed is one no tag will ever carry.
#[test]
fn preflight_stops_on_a_shared_bump_below_a_familys_newest_tag() {
    if !tool_on_path("git") {
        eprintln!("skipping: git not on PATH");
        return;
    }
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"core\", \"tools\"]\nresolver = \"2\"\n[workspace.package]\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    for name in ["core", "tools"] {
        std::fs::create_dir_all(root.join(name).join("src")).unwrap();
        std::fs::write(
            root.join(name).join("Cargo.toml"),
            format!("[package]\nname = \"{name}\"\nversion.workspace = true\nedition = \"2021\"\n"),
        )
        .unwrap();
        std::fs::write(root.join(name).join("src/lib.rs"), "").unwrap();
    }
    std::fs::write(
        root.join(".anodizer.yaml"),
        "project_name: proj\ncrates:\n  - name: core\n    path: core\n    tag_template: \"v{{ Version }}\"\n  - name: tools\n    path: tools\n    tag_template: \"tools-v{{ Version }}\"\n",
    )
    .unwrap();
    run_git(root, &["init", "-q", "-b", "master"]);
    run_git(root, &["config", "user.email", "test@test.com"]);
    run_git(root, &["config", "user.name", "Test"]);
    run_git(root, &["add", "-A"]);
    run_git(root, &["commit", "-q", "-m", "init"]);
    run_git(root, &["tag", "v0.1.0"]);
    run_git(root, &["tag", "tools-v0.3.0"]);
    run_git(root, &["commit", "-q", "--allow-empty", "-m", "feat: one"]);
    let out = anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
        .current_dir(root)
        .env("NO_COLOR", "1")
        .arg("preflight")
        .output()
        .expect("spawn anodizer preflight");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "preflight must stop; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains(
            "cannot tag version 0.2.0: tag family 'tools-v{{ Version }}' already holds \
             tools-v0.3.0; set [workspace.package].version above 0.3.0, or pass --version"
        ),
        "stderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("Reconcile state"),
        "no probe ran; stderr:\n{stderr}"
    );
}
