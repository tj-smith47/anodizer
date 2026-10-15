//! Podman backend integration coverage.
//!
//! These tests drive the public API of `anodizer-stage-docker`'s
//! podman path end-to-end at the command-construction level, mirroring
//! how the docker stage assembles argv before spawning `podman build`.
//! They exercise:
//!
//! - Linux-only enforcement on `resolve_backend(Some("podman"))`.
//! - Buildx-only flag rejection under `use: podman` (the full
//!   `BUILDX_ONLY_FLAGS` set).
//! - Argv shape of `build_docker_v2_command` with `backend = Some("podman")`
//!   — confirms buildx-only switches (`--push`, `--load`, `--attest=*`,
//!   `--metadata-file`) are omitted while podman-compatible flags
//!   (`--build-arg`, `--label`, `--platform`, `--tag`) survive.
//!
//! A "real" `podman manifest push` test would require a live registry and
//! a `podman` binary on `PATH`; both are out of scope for a unit-test
//! harness. The argv-level coverage here holds the spec the builders must
//! adhere to, so any future regression that silently sneaks a buildx-only
//! flag through fails CI on every OS.
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

use anodizer_stage_docker::{
    build_podman_push_commands, enforce_podman_linux_only, podman_push_digest_file,
    resolve_backend, validate_podman_flag_compat,
};
// Argv-shape assertions only run on linux (podman is linux-only), so the
// builder API they exercise is in scope solely for that target.
#[cfg(target_os = "linux")]
use anodizer_stage_docker::{DockerV2Spec, build_docker_v2_command};

#[cfg(target_os = "linux")]
#[test]
fn podman_resolves_to_podman_build_on_linux() {
    let (bin, sub) = resolve_backend(Some("podman"), false).expect("linux host resolves podman");
    assert_eq!(bin, "podman");
    assert_eq!(sub, vec!["build"]);
}

#[cfg(not(target_os = "linux"))]
#[test]
fn podman_rejected_on_non_linux_with_clear_error() {
    let err = resolve_backend(Some("podman"), false).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("Linux only"),
        "non-linux host must reject podman, got: {msg}"
    );
}

#[cfg(not(target_os = "linux"))]
#[test]
fn enforce_podman_linux_only_errors_on_non_linux() {
    let err = enforce_podman_linux_only().unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.contains("Linux only"), "got: {msg}");
}

#[cfg(target_os = "linux")]
#[test]
fn enforce_podman_linux_only_ok_on_linux() {
    enforce_podman_linux_only().expect("linux host passes");
}

#[test]
fn buildx_only_flags_rejected_for_podman_path() {
    for flag in [
        "--rewrite-timestamp",
        "--sbom",
        "--sbom=true",
        "--provenance=false",
        "--attest=type=sbom",
        "--output=type=oci,dest=/tmp/x.tar",
        "--cache-from=type=gha",
        "--cache-to=type=gha,mode=max",
    ] {
        let err = validate_podman_flag_compat(&[flag.to_string()])
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("buildx-only"),
            "flag {flag} must be rejected, got: {err}"
        );
    }
}

#[test]
fn podman_compatible_flags_pass_validation() {
    validate_podman_flag_compat(&[
        "--build-arg=FOO=bar".to_string(),
        "--label=org.opencontainers.image.title=demo".to_string(),
        "--platform=linux/amd64".to_string(),
        "--tag=ghcr.io/owner/app:v1".to_string(),
        "--no-cache".to_string(),
        "--pull-always".to_string(),
    ])
    .expect("non-buildx-only flags must pass under podman");
}

#[cfg(target_os = "linux")]
#[test]
fn podman_v2_command_shape_matches_spec() {
    let cmd = build_docker_v2_command(&DockerV2Spec {
        staging_dir: "/tmp/staging",
        platforms: &["linux/amd64"],
        image_tags: &["ghcr.io/owner/app:v1".to_string()],
        build_args: &[("VERSION".to_string(), "1.0.0".to_string())],
        annotations: &[],
        labels: &[(
            "org.opencontainers.image.title".to_string(),
            "demo".to_string(),
        )],
        flags: &["--no-cache".to_string()],
        sbom: false,
        push: true,
        load: true,
        backend: Some("podman"),
    })
    .expect("podman spec valid on linux");

    assert_eq!(cmd[0], "podman");
    assert_eq!(cmd[1], "build");
    assert!(cmd.contains(&"--no-cache".to_string()));
    assert!(cmd.contains(&"--build-arg".to_string()));
    assert!(cmd.contains(&"--label".to_string()));
    assert!(cmd.contains(&"--platform=linux/amd64".to_string()));
    assert!(
        !cmd.iter().any(|a| a.starts_with("--iidfile=")),
        "podman's iidfile holds a local image ID, not the digest a registry \
         serves, so no digest is captured from a podman build: {cmd:?}"
    );
    for forbidden in ["--push", "--load", "--attest=type=sbom"] {
        assert!(
            !cmd.iter().any(|a| a == forbidden),
            "podman command must not contain buildx-only {forbidden}: {cmd:?}"
        );
    }

    // Single-platform podman names the target with `--tag`, never `--manifest`.
    assert!(
        cmd.windows(2)
            .any(|w| w[0] == "--tag" && w[1] == "ghcr.io/owner/app:v1"),
        "single-platform podman must use --tag: {cmd:?}"
    );
    assert!(
        !cmd.iter().any(|a| a == "--manifest"),
        "single-platform podman must NOT use --manifest: {cmd:?}"
    );
}

/// Multi-platform podman MUST name the build target with `--manifest <name>`
/// (NOT `--tag`). Per the podman-build docs, a multi-platform `--tag` build
/// does not assemble a local manifest list, so the subsequent
/// `podman manifest push --all` would publish nothing valid. This test fails
/// before the `--manifest` fix went in (the build emitted `--tag`).
#[cfg(target_os = "linux")]
#[test]
fn podman_multi_platform_build_uses_manifest_not_tag() {
    let cmd = build_docker_v2_command(&DockerV2Spec {
        staging_dir: "/tmp/staging",
        platforms: &["linux/amd64", "linux/arm64"],
        image_tags: &["ghcr.io/owner/app:v1".to_string()],
        build_args: &[],
        annotations: &[],
        labels: &[],
        flags: &[],
        sbom: false,
        push: true,
        load: false,
        backend: Some("podman"),
    })
    .expect("podman multi-platform spec valid on linux");

    assert_eq!(cmd[0], "podman");
    assert_eq!(cmd[1], "build");
    assert!(
        cmd.contains(&"--platform=linux/amd64,linux/arm64".to_string()),
        "both platforms must be passed: {cmd:?}"
    );
    assert!(
        cmd.windows(2)
            .any(|w| w[0] == "--manifest" && w[1] == "ghcr.io/owner/app:v1"),
        "multi-platform podman must name the target with --manifest: {cmd:?}"
    );
    assert!(
        !cmd.iter().any(|a| a == "--tag"),
        "multi-platform podman must NOT use --tag (does not build a manifest list): {cmd:?}"
    );
    assert!(
        !cmd.iter().any(|a| a.starts_with("--iidfile")),
        "multi-platform podman must NOT pass --iidfile: {cmd:?}"
    );
    assert!(
        !cmd.iter().any(|a| a.starts_with("--metadata-file")),
        "podman build has no --metadata-file (buildx-only): {cmd:?}"
    );
}

/// Push verb depends on arity: single-platform → `podman push <tag>`,
/// multi-platform → `podman manifest push --all <tag>` (the `--all` pushes the
/// list's per-arch contents, which a downstream manifest resolve depends on).
#[test]
fn podman_push_verb_depends_on_platform_arity() {
    let tags = vec!["ghcr.io/owner/app:v1".to_string()];
    let staging = std::path::Path::new("/stage");
    let digestfile = format!(
        "--digestfile={}",
        podman_push_digest_file(staging, "ghcr.io/owner/app:v1").display()
    );

    let single = build_podman_push_commands(&tags, false, staging);
    assert_eq!(
        single,
        vec![vec![
            "podman".to_string(),
            "push".to_string(),
            digestfile.clone(),
            "ghcr.io/owner/app:v1".to_string(),
        ]],
        "single-platform podman publishes with plain `podman push`"
    );

    let multi = build_podman_push_commands(&tags, true, staging);
    assert_eq!(
        multi,
        vec![vec![
            "podman".to_string(),
            "manifest".to_string(),
            "push".to_string(),
            "--all".to_string(),
            digestfile,
            "ghcr.io/owner/app:v1".to_string(),
        ]],
        "multi-platform podman publishes with `podman manifest push --all`"
    );
}

/// The recorded `--digestfile` measurement agrees with itself: for each push
/// verb, the digest podman wrote and the `Docker-Content-Digest` the registry
/// then served for the same tag are one value.
///
/// The stage records the digestfile value as `{{ Digest }}` and the release's
/// docker landing check compares it to what the registry serves, so a
/// disagreement between the two would fail a release after the push. The
/// transcript is a recording, not a live probe: it is the verbatim stdout of
/// the script committed beside it, which runs podman and a throwaway
/// `registry:2` under docker. Editing it to a disagreeing pair, or to a
/// request the script never made, fails here.
#[test]
fn the_recorded_podman_digestfile_equals_what_the_registry_served() {
    const RECORDING: &str = include_str!("data/podman-digestfile-vs-registry.txt");
    const SCRIPT: &str = include_str!("data/podman-digestfile-measure.sh");

    let digests: Vec<&str> = RECORDING
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("sha256:"))
        .chain(RECORDING.lines().filter_map(|line| {
            line.trim()
                .strip_prefix("Docker-Content-Digest: ")
                .map(str::trim)
        }))
        .collect();
    // Two written digests followed by the two served ones, in verb order.
    assert_eq!(digests.len(), 4, "the recording lost a digest: {digests:?}");
    assert_eq!(digests[0], digests[2], "podman push");
    assert_eq!(digests[1], digests[3], "podman manifest push");
    assert_ne!(
        digests[0], digests[1],
        "an image manifest and a manifest list are different objects"
    );

    assert!(
        RECORDING.contains("podman-digestfile-measure.sh"),
        "the transcript must name the script that regenerates it"
    );
    // The registry answers a manifest request under the media types it was
    // asked for, so a transcript whose `Accept:` the script never sends
    // records a digest for a request nobody can repeat.
    let accepts: Vec<&str> = RECORDING
        .lines()
        .filter_map(|line| line.trim().strip_prefix("$ curl -i -H 'Accept: "))
        .filter_map(|rest| rest.strip_suffix("' \\"))
        .collect();
    assert_eq!(
        accepts.len(),
        2,
        "the recording lost a request: {accepts:?}"
    );
    for accept in accepts {
        assert!(
            SCRIPT.contains(accept),
            "the script sends no request accepting '{accept}'"
        );
    }
    for verb in [
        "podman push --tls-verify=false --digestfile=",
        "podman manifest push --tls-verify=false",
    ] {
        assert!(
            RECORDING.contains(verb),
            "the recording lost the `{verb}` measurement"
        );
    }

    // The docs page reproduces this transcript, and a retyped request there
    // would document a measurement nobody made. Only the indentation differs.
    let docs = anodizer_core::test_helpers::docs_pages::read_docs_page("packages/podman.md");
    let mut requests = 0;
    let mut lines = RECORDING.lines().map(str::trim).peekable();
    while let Some(line) = lines.next() {
        if !line.starts_with("$ curl -i") {
            continue;
        }
        requests += 1;
        let url = lines.peek().copied().unwrap_or_default();
        for recorded in [line, url] {
            assert!(
                docs.contains(recorded),
                "the docs page lost the measured request: {recorded}"
            );
        }
    }
    assert_eq!(requests, 2, "the recording lost a request");
    // The page exists for the four digests and their two equalities; a page
    // that kept the requests and retyped a digest would document a
    // measurement that never matched.
    for digest in &digests {
        assert!(
            docs.contains(digest),
            "the docs page lost the measured digest: {digest}"
        );
    }
}
