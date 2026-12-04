use super::*;

#[test]
fn load_preserved_context_rejects_missing_file() {
    let tmp = tempfile::tempdir().unwrap();
    let err = load_preserved_context(&tmp.path().join("context.json")).unwrap_err();
    let msg = format!("{:#}", err);
    assert!(
        msg.contains("publish-only: missing"),
        "error should name the publish-only path; got: {msg}"
    );
    assert!(
        msg.contains("--preserve-dist"),
        "error should point at the preserve-dist flag; got: {msg}"
    );
    // The error must use the literal `<dist-dir>` placeholder, not
    // a `path.parent()` interpolation that would emit "." for
    // relative paths and confuse the operator on the recovery hint.
    assert!(
        msg.contains("<dist-dir>"),
        "error should use the literal <dist-dir> placeholder; got: {msg}"
    );
}

#[test]
fn load_preserved_context_parses_minimal_json() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("context.json");
    std::fs::write(
            &path,
            r#"{"artifacts":[{"name":"a.tar.gz","path":"a.tar.gz","sha256":"sha256:abc","size":42}],"targets":["x86_64-unknown-linux-gnu"],"version":"0.1.0","commit":"deadbeefcafe"}"#,
        )
        .unwrap();
    let parsed = load_preserved_context(&path).unwrap();
    assert_eq!(parsed.version, "0.1.0");
    assert_eq!(parsed.commit, "deadbeefcafe");
    assert_eq!(parsed.targets, vec!["x86_64-unknown-linux-gnu"]);
    assert_eq!(parsed.artifacts.len(), 1);
    assert_eq!(parsed.artifacts[0].name, "a.tar.gz");
}

#[test]
fn load_preserved_context_tolerates_missing_fields() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("context.json");
    std::fs::write(&path, r#"{}"#).unwrap();
    let parsed = load_preserved_context(&path).unwrap();
    assert!(parsed.artifacts.is_empty());
    assert!(parsed.targets.is_empty());
    assert_eq!(parsed.version, "");
    assert_eq!(parsed.commit, "");
}

// discover_sharded_manifests / .tmp skip

#[test]
fn discover_sharded_manifests_skips_tmp_siblings_uniformly() {
    // Both manifest families (`context`, `artifacts`) must skip a
    // `*.tmp` file the harness's atomic-rename writer may have
    // left mid-crash — a leftover scratch file never represents a
    // committed manifest, regardless of which base it sits next to.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("context.json"), "{}").unwrap();
    std::fs::write(tmp.path().join("context.json.tmp"), "garbage").unwrap();
    std::fs::write(tmp.path().join("artifacts.json"), "[]").unwrap();
    std::fs::write(tmp.path().join("artifacts.json.tmp"), "garbage").unwrap();
    std::fs::write(tmp.path().join("artifacts-linux.json"), "[]").unwrap();
    std::fs::write(tmp.path().join("artifacts-linux.json.tmp"), "garbage").unwrap();

    let ctx = discover_sharded_manifests(tmp.path(), anodizer_core::dist::CONTEXT_JSON).unwrap();
    let names: Vec<String> = ctx
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
        .collect();
    assert_eq!(names, vec!["context.json"], "tmp siblings must be skipped");

    let arts = discover_sharded_manifests(tmp.path(), anodizer_core::dist::ARTIFACTS_JSON).unwrap();
    let names: Vec<String> = arts
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
        .collect();
    assert_eq!(
        names,
        vec!["artifacts-linux.json", "artifacts.json"],
        "artifacts family must also skip .tmp; got {names:?}"
    );
}

// un-suffixed + suffixed coexistence

#[test]
fn collision_check_errors_when_unsuffixed_and_suffixed_both_present_context() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("context.json"), "{}").unwrap();
    std::fs::write(tmp.path().join("context-linux.json"), "{}").unwrap();
    let err = check_no_unsuffixed_suffixed_collision(tmp.path(), "context").unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("context.json") && msg.contains("context-linux.json"),
        "error should name both colliding manifests; got: {msg}"
    );
    assert!(
        msg.contains("upload-artifact merged"),
        "error should name the symptom hypothesis; got: {msg}"
    );
}

#[test]
fn collision_check_errors_when_unsuffixed_and_suffixed_both_present_artifacts() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("artifacts.json"), "[]").unwrap();
    std::fs::write(tmp.path().join("artifacts-darwin.json"), "[]").unwrap();
    let err = check_no_unsuffixed_suffixed_collision(tmp.path(), "artifacts").unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("artifacts.json") && msg.contains("artifacts-darwin.json"),
        "error should name both colliding manifests; got: {msg}"
    );
}

#[test]
fn collision_check_ok_for_unsuffixed_alone() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("context.json"), "{}").unwrap();
    check_no_unsuffixed_suffixed_collision(tmp.path(), "context")
        .expect("unsuffixed-only must be fine");
}

#[test]
fn collision_check_ok_for_suffixed_only() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("context-a.json"), "{}").unwrap();
    std::fs::write(tmp.path().join("context-b.json"), "{}").unwrap();
    check_no_unsuffixed_suffixed_collision(tmp.path(), "context")
        .expect("suffixed-only must be fine");
}

#[test]
fn collision_check_ignores_tmp_sibling_of_suffixed() {
    // A leftover `*.tmp` next to a single un-suffixed manifest
    // must NOT trip the collision check (the tmp file is harness
    // crash debris, not a real shard manifest).
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("context.json"), "{}").unwrap();
    std::fs::write(tmp.path().join("context-linux.json.tmp"), "garbage").unwrap();
    check_no_unsuffixed_suffixed_collision(tmp.path(), "context")
        .expect(".tmp sibling must not trigger collision");
}

// merge_preserved_contexts cross-checks

fn ctx_entry(version: &str, commit: &str) -> PreservedDistContext {
    PreservedDistContext {
        artifacts: vec![],
        targets: vec![],
        version: version.to_string(),
        commit: commit.to_string(),
        selection: vec![],
    }
}

#[test]
fn merge_preserved_contexts_bails_when_commit_empty_everywhere() {
    let contexts = vec![
        (PathBuf::from("context-a.json"), ctx_entry("0.1.0", "")),
        (PathBuf::from("context-b.json"), ctx_entry("0.1.0", "")),
    ];
    let err = merge_preserved_contexts(&contexts).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("no context manifest carried a `commit`"),
        "expected commit-missing diagnostic; got: {msg}"
    );
}

#[test]
fn merge_preserved_contexts_bails_on_commit_mismatch_across_shards() {
    let contexts = vec![
        (
            PathBuf::from("context-a.json"),
            ctx_entry("0.1.0", "deadbeefcafe"),
        ),
        (
            PathBuf::from("context-b.json"),
            ctx_entry("0.1.0", "ba5eba11feed"),
        ),
    ];
    let err = merge_preserved_contexts(&contexts).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("records commit") && msg.contains("merged set is"),
        "expected per-shard commit-mismatch diagnostic; got: {msg}"
    );
    assert!(
        msg.contains("context-b.json"),
        "diagnostic must name the dissenting shard; got: {msg}"
    );
}

#[test]
fn merge_preserved_contexts_bails_on_version_mismatch_across_shards() {
    let contexts = vec![
        (
            PathBuf::from("context-a.json"),
            ctx_entry("0.1.0", "deadbeefcafe"),
        ),
        (
            PathBuf::from("context-b.json"),
            ctx_entry("0.2.0", "deadbeefcafe"),
        ),
    ];
    let err = merge_preserved_contexts(&contexts).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("records version") && msg.contains("merged set is"),
        "expected per-shard version-mismatch diagnostic; got: {msg}"
    );
    assert!(
        msg.contains("context-b.json"),
        "diagnostic must name the dissenting shard; got: {msg}"
    );
}

#[test]
fn merge_preserved_contexts_accepts_consistent_shards() {
    let contexts = vec![
        (
            PathBuf::from("context-a.json"),
            ctx_entry("0.1.0", "deadbeefcafe"),
        ),
        (
            PathBuf::from("context-b.json"),
            ctx_entry("0.1.0", "deadbeefcafe"),
        ),
    ];
    let merged = merge_preserved_contexts(&contexts).expect("consistent shards must merge");
    assert_eq!(merged.commit, "deadbeefcafe");
    assert_eq!(merged.version, "0.1.0");
}

#[test]
fn merge_preserved_contexts_tolerates_one_shard_with_empty_commit() {
    // Half-populated shards (some carry commit, others empty) are
    // fine: the empty entries simply don't anchor the merged
    // value. The cross-check only fires when a non-empty entry
    // disagrees.
    let contexts = vec![
        (PathBuf::from("context-a.json"), ctx_entry("0.1.0", "")),
        (
            PathBuf::from("context-b.json"),
            ctx_entry("0.1.0", "deadbeefcafe"),
        ),
    ];
    let merged = merge_preserved_contexts(&contexts).expect("mixed-empty shards must merge");
    assert_eq!(merged.commit, "deadbeefcafe");
}

// detect_duplicate_paths_in

#[test]
fn detect_duplicate_paths_in_passes_on_unique_set() {
    let paths = [Path::new("a.tar.gz"), Path::new("b.tar.gz")];
    crate::commands::helpers::detect_duplicate_paths(paths).expect("unique paths must pass");
}

#[test]
fn detect_duplicate_paths_in_flags_repeated_path() {
    let paths = [
        Path::new("a.tar.gz"),
        Path::new("b.tar.gz"),
        Path::new("a.tar.gz"),
    ];
    let err = crate::commands::helpers::detect_duplicate_paths(paths).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("a.tar.gz"),
        "error must name the duplicated path; got: {msg}"
    );
    assert!(
        msg.contains("(2×)"),
        "error must show the duplicate count; got: {msg}"
    );
    assert!(
        msg.contains("shards overlapped"),
        "error must name the matrix-overlap hypothesis; got: {msg}"
    );
}

// detect_missing_files_in

#[test]
fn detect_missing_files_in_passes_when_all_present() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a.tar.gz");
    std::fs::write(&a, b"x").unwrap();
    // Mix absolute (the loader's default shape) and relative paths
    // to ensure both code paths are exercised.
    std::fs::write(tmp.path().join("rel.tar.gz"), b"x").unwrap();
    let paths = [a.as_path(), Path::new("rel.tar.gz")];
    crate::commands::helpers::detect_missing_files(paths, tmp.path())
        .expect("all present must pass");
}

#[test]
fn detect_missing_files_in_errors_on_absent_absolute_path() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("does-not-exist.tar.gz");
    let paths = [missing.as_path()];
    let err = crate::commands::helpers::detect_missing_files(paths, tmp.path()).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("does-not-exist.tar.gz"),
        "error must name the missing file; got: {msg}"
    );
    assert!(
        msg.contains("preserved dist is incomplete"),
        "error must name the incomplete-dist hypothesis; got: {msg}"
    );
}

#[test]
fn detect_missing_files_in_errors_on_absent_relative_path() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = [Path::new("rel-missing.tar.gz")];
    let err = crate::commands::helpers::detect_missing_files(paths, tmp.path()).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("rel-missing.tar.gz"),
        "error must name the missing relative file; got: {msg}"
    );
}

#[test]
fn detect_missing_files_in_ignores_files_not_in_manifest() {
    // Files that exist in dist/ but are NOT in the manifest are
    // fine — the cross-check only flags MISSING references, not
    // unreferenced files (metadata.json, harness logs, etc.).
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a.tar.gz");
    std::fs::write(&a, b"x").unwrap();
    std::fs::write(tmp.path().join("metadata.json"), b"{}").unwrap();
    std::fs::write(tmp.path().join("orphan.tar.gz"), b"x").unwrap();
    let paths = [a.as_path()];
    crate::commands::helpers::detect_missing_files(paths, tmp.path())
        .expect("unreferenced dist files must not trigger the check");
}

// hash_verify_preserved_dist

/// `sha256("hello world")` — fixed literal so the matching-bytes
/// test doesn't recompute the hash via the very function under test.
const HELLO_WORLD_SHA256: &str = "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9";

#[test]
fn hash_verify_preserved_dist_accepts_matching_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("hello.txt"), b"hello world").unwrap();
    let ctx = PreservedDistContext {
        artifacts: vec![PreservedArtifact {
            name: "hello.txt".into(),
            path: "hello.txt".into(),
            sha256: format!("sha256:{HELLO_WORLD_SHA256}"),
            size: 11,
            unsigned_sha256: None,
        }],
        ..PreservedDistContext::default()
    };
    hash_verify_preserved_dist(
        &ctx,
        tmp.path(),
        &Default::default(),
        &Default::default(),
        &Default::default(),
    )
    .expect("matching bytes must verify clean");
}

#[test]
fn hash_verify_preserved_dist_rejects_mismatched_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let rel = "hello.txt";
    std::fs::write(tmp.path().join(rel), b"hello world").unwrap();
    let ctx = PreservedDistContext {
        artifacts: vec![PreservedArtifact {
            name: rel.into(),
            path: rel.into(),
            // Wrong hash on purpose — drives the mismatch branch.
            sha256: "sha256:0000000000000000000000000000000000000000000000000000000000000000"
                .into(),
            size: 11,
            unsigned_sha256: None,
        }],
        ..PreservedDistContext::default()
    };
    let err = hash_verify_preserved_dist(
        &ctx,
        tmp.path(),
        &Default::default(),
        &Default::default(),
        &Default::default(),
    )
    .unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("diverge"),
        "error must include the divergence wording; got: {msg}"
    );
    assert!(
        msg.contains(rel),
        "error must name the offending file; got: {msg}"
    );
}

/// Regression test for the multi-shard ephemeral-signature
/// false-positive. cosign's ECDSA nonce makes per-shard signatures
/// of identical content diverge by design; each shard's context.json
/// records its own .sig hash, but only ONE shard's file wins the
/// `actions/download-artifact merge-multiple: true` race. The merged
/// context references the others' hashes which CANNOT match the
/// surviving bytes. Since `strip_ephemeral_signatures` discards
/// these files and `SignStage` produces the production-key
/// signatures, the hash-verify must skip them rather than block
/// the publish.
#[test]
fn hash_verify_preserved_dist_skips_ephemeral_signatures() {
    let tmp = tempfile::tempdir().unwrap();
    // Plant a `.sig` whose bytes do NOT match the recorded hash.
    // A non-skipping verify would error here.
    std::fs::write(tmp.path().join("foo.tar.gz.sha256.sig"), b"shard-A-bytes").unwrap();
    let ctx = PreservedDistContext {
        artifacts: vec![PreservedArtifact {
            name: "foo.tar.gz.sha256.sig".into(),
            path: "foo.tar.gz.sha256.sig".into(),
            // Hash of unrelated bytes — exercises the skip path.
            sha256: format!("sha256:{HELLO_WORLD_SHA256}"),
            size: 13,
            unsigned_sha256: None,
        }],
        ..PreservedDistContext::default()
    };
    hash_verify_preserved_dist(
        &ctx,
        tmp.path(),
        &Default::default(),
        &Default::default(),
        &Default::default(),
    )
    .expect("ephemeral .sig paths must skip hash-verify");
}

#[test]
fn hash_verify_preserved_dist_skips_pem_and_asc() {
    // Same guarantee for the `.pem` (cosign cert) and `.asc` (gpg
    // armored sig) suffixes. Both are produced by SignStage's
    // ephemeral path and replaced on re-sign.
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("foo.pem"), b"cert-A").unwrap();
    std::fs::write(tmp.path().join("foo.asc"), b"asc-A").unwrap();
    let ctx = PreservedDistContext {
        artifacts: vec![
            PreservedArtifact {
                name: "foo.pem".into(),
                path: "foo.pem".into(),
                sha256: format!("sha256:{HELLO_WORLD_SHA256}"),
                size: 6,
                unsigned_sha256: None,
            },
            PreservedArtifact {
                name: "foo.asc".into(),
                path: "foo.asc".into(),
                sha256: format!("sha256:{HELLO_WORLD_SHA256}"),
                size: 5,
                unsigned_sha256: None,
            },
        ],
        ..PreservedDistContext::default()
    };
    hash_verify_preserved_dist(
        &ctx,
        tmp.path(),
        &Default::default(),
        &Default::default(),
        &Default::default(),
    )
    .expect("ephemeral .pem / .asc paths must skip hash-verify");
}

/// Regression: cross-shard duplicate paths with diverging recorded
/// hashes (e.g. `anodizer-<ver>-source.tar.gz` produced
/// independently on every shard with subtle git/tar/locale variance)
/// end up in the merged context multiple times. Only ONE shard's bytes
/// survive `download-artifact merge-multiple` on disk; the others'
/// claims cannot match. hash-verify must accept the path as soon as
/// the disk bytes match ANY shard's recorded hash, not bail because
/// some shards disagree with disk.
#[test]
fn hash_verify_preserved_dist_accepts_when_any_shard_matches_disk() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("source.tar.gz"), b"hello world").unwrap();
    let ctx = PreservedDistContext {
        artifacts: vec![
            // Shard A: WRONG hash (would fail alone).
            PreservedArtifact {
                name: "source.tar.gz".into(),
                path: "source.tar.gz".into(),
                sha256: "sha256:0000000000000000000000000000000000000000000000000000000000000000"
                    .into(),
                size: 11,
                unsigned_sha256: None,
            },
            // Shard B: correct hash → verifies the merged context.
            PreservedArtifact {
                name: "source.tar.gz".into(),
                path: "source.tar.gz".into(),
                sha256: format!("sha256:{HELLO_WORLD_SHA256}"),
                size: 11,
                unsigned_sha256: None,
            },
            // Shard C: another WRONG hash (asserts iteration doesn't
            // short-circuit on the first mismatch).
            PreservedArtifact {
                name: "source.tar.gz".into(),
                path: "source.tar.gz".into(),
                sha256: "sha256:1111111111111111111111111111111111111111111111111111111111111111"
                    .into(),
                size: 11,
                unsigned_sha256: None,
            },
        ],
        ..PreservedDistContext::default()
    };
    hash_verify_preserved_dist(
        &ctx,
        tmp.path(),
        &Default::default(),
        &Default::default(),
        &Default::default(),
    )
    .expect("cross-shard duplicate must verify when any shard's hash matches disk");
}

/// Counterpart: if NO shard's recorded hash matches disk, the
/// verifier must still bail and report every shard's expected hash
/// in the error so the operator can audit which shards diverged.
#[test]
fn hash_verify_preserved_dist_bails_when_no_shard_matches_disk() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("source.tar.gz"), b"hello world").unwrap();
    let ctx = PreservedDistContext {
        artifacts: vec![
            PreservedArtifact {
                name: "source.tar.gz".into(),
                path: "source.tar.gz".into(),
                sha256: "sha256:0000000000000000000000000000000000000000000000000000000000000000"
                    .into(),
                size: 11,
                unsigned_sha256: None,
            },
            PreservedArtifact {
                name: "source.tar.gz".into(),
                path: "source.tar.gz".into(),
                sha256: "sha256:1111111111111111111111111111111111111111111111111111111111111111"
                    .into(),
                size: 11,
                unsigned_sha256: None,
            },
        ],
        ..PreservedDistContext::default()
    };
    let err = hash_verify_preserved_dist(
        &ctx,
        tmp.path(),
        &Default::default(),
        &Default::default(),
        &Default::default(),
    )
    .unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("recorded across 2 shards"),
        "error must name the shard count; got: {msg}"
    );
    assert!(
        msg.contains("source.tar.gz"),
        "error must name the offending file; got: {msg}"
    );
}

#[test]
fn hash_verify_preserved_dist_rejects_missing_file() {
    let tmp = tempfile::tempdir().unwrap();
    let ctx = PreservedDistContext {
        artifacts: vec![PreservedArtifact {
            name: "absent.tar.gz".into(),
            path: "absent.tar.gz".into(),
            sha256: format!("sha256:{HELLO_WORLD_SHA256}"),
            size: 11,
            unsigned_sha256: None,
        }],
        ..PreservedDistContext::default()
    };
    let err = hash_verify_preserved_dist(
        &ctx,
        tmp.path(),
        &Default::default(),
        &Default::default(),
        &Default::default(),
    )
    .unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("hashing preserved artifact"),
        "error must include the hash-failure wording; got: {msg}"
    );
    assert!(
        msg.contains("absent.tar.gz"),
        "error must name the missing file; got: {msg}"
    );
}

/// Cleanup must drop the stale per-shard `artifacts-<shard>.json`
/// manifests but leave `context-<shard>.json` alone — see the
/// function-level doc-comment on `cleanup_shard_manifests`.
#[test]
fn cleanup_shard_manifests_removes_only_artifacts_shards_leaves_context() {
    use anodizer_core::log::Verbosity;
    let tmp = tempfile::tempdir().unwrap();
    let dist = tmp.path();
    // Set up: one un-suffixed artifacts.json (the canonical), three
    // sharded artifacts-*.json, three sharded context-*.json.
    std::fs::write(dist.join("artifacts.json"), b"[]").unwrap();
    std::fs::write(dist.join("artifacts-ubuntu-latest.json"), b"[]").unwrap();
    std::fs::write(dist.join("artifacts-macos-latest.json"), b"[]").unwrap();
    std::fs::write(dist.join("artifacts-windows-x86_64.json"), b"[]").unwrap();
    std::fs::write(dist.join("context-ubuntu-latest.json"), b"{}").unwrap();
    std::fs::write(dist.join("context-macos-latest.json"), b"{}").unwrap();

    let log = StageLogger::new("test", Verbosity::Quiet);
    cleanup_shard_manifests(dist, &log);

    // Canonical artifacts.json survives.
    assert!(dist.join("artifacts.json").is_file());
    // Sharded artifacts-* are gone.
    assert!(!dist.join("artifacts-ubuntu-latest.json").exists());
    assert!(!dist.join("artifacts-macos-latest.json").exists());
    assert!(!dist.join("artifacts-windows-x86_64.json").exists());
    // Context shards SURVIVE — there's no un-suffixed replacement, so
    // the only manifest the next retry could use must survive.
    assert!(dist.join("context-ubuntu-latest.json").is_file());
    assert!(dist.join("context-macos-latest.json").is_file());
}

/// Filter contract for the inlined missing-file check, through the predicate
/// the call site itself uses. A raw binary still pointing at the build
/// worktree is skipped — the harness never carried it into `dist/`. One the
/// harness preserved under `_preserved-bin/` flows through: `binary_signs:`
/// signs that file and the release uploads it, so a missing one is a defect.
/// Every other kind flows through as before.
#[test]
fn missing_file_check_skips_only_unpreserved_raw_binaries() {
    use anodizer_core::artifact::{Artifact, ArtifactKind};
    use anodizer_core::context::{Context, ContextOptions};

    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());

    let seeds: [(ArtifactKind, &str); 5] = [
        (ArtifactKind::Binary, ".det-tmp/target/release/widget"),
        (
            ArtifactKind::UniversalBinary,
            ".det-tmp/target/universal/widget",
        ),
        (
            ArtifactKind::Binary,
            "_preserved-bin/x86_64-unknown-linux-gnu/widget",
        ),
        (ArtifactKind::Archive, "widget-linux.tar.gz"),
        (ArtifactKind::Checksum, "checksums.txt"),
    ];
    for (kind, path) in seeds {
        ctx.artifacts.add(Artifact {
            kind,
            name: path.to_string(),
            path: std::path::PathBuf::from(path),
            target: None,
            crate_name: String::new(),
            metadata: Default::default(),
            size: None,
        });
    }

    let kept: Vec<String> = ctx
        .artifacts
        .all()
        .iter()
        .filter(|a| {
            !matches!(a.kind, ArtifactKind::Metadata)
                && !super::per_crate::is_unpreserved_raw_binary(a)
                && !anodizer_core::artifact::is_directory_bundle_artifact(a)
        })
        .map(|a| a.path.display().to_string())
        .collect();

    assert_eq!(
        kept,
        vec![
            "_preserved-bin/x86_64-unknown-linux-gnu/widget".to_string(),
            "widget-linux.tar.gz".to_string(),
            "checksums.txt".to_string(),
        ],
        "a preserved raw binary is checked; an unpreserved one is not"
    );
}

// detect_dist_layout tests

fn write_context_file(dir: &std::path::Path, name: &str) {
    let content = r#"{"artifacts":[],"targets":[],"version":"0.0.0","commit":"abc"}"#;
    std::fs::write(dir.join(name), content).unwrap();
}

fn layout_test_log() -> StageLogger {
    StageLogger::new("layout-test", anodizer_core::log::Verbosity::Quiet)
}

#[test]
fn detect_layout_flat_single_context() {
    let tmp = tempfile::tempdir().unwrap();
    write_context_file(tmp.path(), "context.json");
    let layout = super::detect_dist_layout(tmp.path(), &layout_test_log()).unwrap();
    assert!(
        matches!(layout, super::DistLayout::Flat),
        "expected Flat, got {layout:?}"
    );
}

#[test]
fn detect_layout_flat_sharded_context() {
    let tmp = tempfile::tempdir().unwrap();
    write_context_file(tmp.path(), "context-linux.json");
    write_context_file(tmp.path(), "context-macos.json");
    let layout = super::detect_dist_layout(tmp.path(), &layout_test_log()).unwrap();
    assert!(
        matches!(layout, super::DistLayout::Flat),
        "expected Flat, got {layout:?}"
    );
}

#[test]
fn detect_layout_per_crate_two_subdirs() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("core");
    let b = tmp.path().join("cli");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    write_context_file(&a, "context.json");
    write_context_file(&b, "context.json");
    let layout = super::detect_dist_layout(tmp.path(), &layout_test_log()).unwrap();
    match layout {
        super::DistLayout::PerCrate(names) => {
            let mut sorted = names.clone();
            sorted.sort();
            assert_eq!(sorted, vec!["cli", "core"]);
        }
        other => panic!("expected PerCrate, got {other:?}"),
    }
}

#[test]
fn detect_layout_ambiguous_flat_and_per_crate() {
    let tmp = tempfile::tempdir().unwrap();
    write_context_file(tmp.path(), "context.json");
    let sub = tmp.path().join("core");
    std::fs::create_dir_all(&sub).unwrap();
    write_context_file(&sub, "context.json");
    let layout = super::detect_dist_layout(tmp.path(), &layout_test_log()).unwrap();
    assert!(
        matches!(layout, super::DistLayout::Ambiguous { .. }),
        "expected Ambiguous, got {layout:?}"
    );
}

#[test]
fn detect_layout_empty_dist_returns_flat() {
    let tmp = tempfile::tempdir().unwrap();
    let layout = super::detect_dist_layout(tmp.path(), &layout_test_log()).unwrap();
    assert!(
        matches!(layout, super::DistLayout::Flat),
        "empty dist must return Flat, got {layout:?}"
    );
}

#[test]
fn detect_layout_subdir_without_context_is_ignored() {
    let tmp = tempfile::tempdir().unwrap();
    write_context_file(tmp.path(), "context-linux.json");
    let sub = tmp.path().join("random-dir");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join("artifact.tar.gz"), b"bytes").unwrap();
    let layout = super::detect_dist_layout(tmp.path(), &layout_test_log()).unwrap();
    assert!(
        matches!(layout, super::DistLayout::Flat),
        "subdir without context.json must not count as per-crate, got {layout:?}"
    );
}

// merge_workspace_skip

#[test]
fn merge_workspace_skip_appends_new_entries() {
    let mut into: Vec<String> = vec![];
    super::merge_workspace_skip(&mut into, &["announce".to_string(), "publish".to_string()]);
    assert_eq!(into, vec!["announce", "publish"]);
}

#[test]
fn merge_workspace_skip_dedupes_existing_cli_entries() {
    // CLI-supplied `--skip announce` plus a workspace
    // `skip: [announce, blob]` must NOT yield `[announce, announce, blob]`
    // — the dedup keeps each stage exactly once so the
    // `should_skip` lookup short-circuits as soon as it finds the
    // first match.
    let mut into: Vec<String> = vec!["announce".to_string()];
    super::merge_workspace_skip(&mut into, &["announce".to_string(), "blob".to_string()]);
    assert_eq!(into, vec!["announce", "blob"]);
}

#[test]
fn merge_workspace_skip_empty_ws_is_noop() {
    let mut into: Vec<String> = vec!["snapcraft-publish".to_string()];
    super::merge_workspace_skip(&mut into, &[]);
    assert_eq!(into, vec!["snapcraft-publish"]);
}

/// Regression: prior to the fix, publish-only per-crate iteration
/// applied the workspace overlay but never propagated
/// `workspaces[].skip:` into the iteration's effective skip list.
/// cfgd-core (a library workspace declaring `skip: [announce]`)
/// ran announce anyway and failed rendering templates that depend
/// on stage-release outputs the announce stage never saw a release
/// from. This asserts the dedup behavior that gates the propagation.
#[test]
fn merge_workspace_skip_propagates_cfgd_core_announce_skip() {
    let mut into: Vec<String> = vec![];
    // Mirrors cfgd's `workspaces[name=cfgd-core].skip: [announce]`.
    super::merge_workspace_skip(&mut into, &["announce".to_string()]);
    assert!(
        into.iter().any(|s| s == "announce"),
        "workspace-level announce skip must propagate; got {:?}",
        into
    );
}

// run_per_crate dist restore

/// Regression: `run_per_crate` re-anchors `ctx.config.dist` onto
/// the per-crate preserved subdir for the duration of each
/// iteration so downstream code reading `ctx.config.dist`
/// (`write_pre_release_metadata`, the GitHub uploader's
/// relative-path resolver) sees the active crate's preserved
/// location. The pre-fix code left `ctx.config.dist` pointing at
/// the workspace-root `./dist`, so cfgd's per-crate metadata.json
/// ended up in the wrong place. The save/restore must hold even
/// when the iteration body errors out — otherwise a partial
/// publish-only run would leak the per-iteration dist into the
/// caller's context.
#[test]
#[serial_test::serial(cwd)]
fn run_per_crate_restores_ctx_config_dist_on_error() {
    use anodizer_core::config::Config;
    use anodizer_core::context::{Context, ContextOptions};

    let _repo = HermeticRepoCwd::committed();
    let tmp = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    let original_dist = tmp.path().join("dist");
    config.dist = original_dist.clone();
    let mut ctx = Context::new(config.clone(), ContextOptions::default());

    // `dist_base` points at a path that doesn't exist; `run_per_crate`
    // will iterate to the first crate, then `run_one_crate_dist`
    // will fail at `detect_dist_layout` / preserved-context discovery.
    // The dist-restore logic must still fire on the Err branch.
    let dist_base = tmp.path().join("missing");
    let log = anodizer_core::log::StageLogger::new(
        "publish-only-restore-test",
        anodizer_core::log::Verbosity::Quiet,
    );
    let opts = RunOpts { dry_run: true };
    let result = run_per_crate(
        &mut ctx,
        &config,
        &log,
        opts,
        dist_base,
        vec!["cfgd".to_string()],
    );
    assert!(
        result.is_err(),
        "iteration must fail when dist_base is absent — fixture precondition"
    );
    assert_eq!(
        ctx.config.dist, original_dist,
        "ctx.config.dist must be restored after the iteration (Ok or Err) \
             so the per-iteration override never leaks into the caller's context"
    );
}

/// Seed `<dist_base>/<name>/` with a minimal but valid EMPTY
/// preserved dist (zero artifacts, commit `deadbeef`) so a
/// `run_per_crate` iteration over `name` runs the real publish-only
/// pipeline to completion in dry-run mode.
fn seed_valid_preserved_dist(dist_base: &std::path::Path, name: &str) {
    let crate_dist = dist_base.join(name);
    std::fs::create_dir_all(&crate_dist).unwrap();
    std::fs::write(
        crate_dist.join("context.json"),
        r#"{"artifacts":[],"targets":[],"version":"0.0.0","commit":"deadbeef"}"#,
    )
    .unwrap();
    std::fs::write(crate_dist.join("artifacts.json"), "[]").unwrap();
}

/// A temp git repo installed as the process cwd for the lifetime of the
/// value, so a test reads git state it owns instead of whatever the process
/// cwd happens to point at.
///
/// The code under test shells to git in the process cwd from two places: the
/// changelog stage (`git tag --list`, `git log HEAD`) and
/// `apply_per_crate_tag`'s `PreviousTag` lookup (`git describe`). Inheriting
/// the process cwd therefore makes a test's result depend on what a
/// concurrently-running cwd swapper has the cwd pointed at.
///
/// A process-wide cwd swap, so every holder must be `#[serial(cwd)]` — which
/// is also what puts it in the same serial group as every other cwd swapper
/// instead of racing them from the unkeyed `#[serial]` group.
struct HermeticRepoCwd {
    // The guard is declared FIRST on purpose: struct fields drop in
    // declaration order, so the cwd is restored before the tempdir it points
    // at is removed.
    _cwd: anodizer_core::test_helpers::CwdGuard,
    _tmp: tempfile::TempDir,
}

impl HermeticRepoCwd {
    /// A repo with no commits. `git describe` fails fast in it — caught and
    /// logged by `apply_per_crate_tag`, leaving `Tag` (what the tag tests
    /// assert) untouched.
    fn empty() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        assert!(
            anodizer_core::test_helpers::output_with_spawn_retry(
                || {
                    let mut cmd = std::process::Command::new("git");
                    cmd.args(["init", "-q"]).current_dir(tmp.path());
                    cmd
                },
                "git",
            )
            .status
            .success(),
            "git init must succeed for the hermetic tag-test repo",
        );
        Self::enter(tmp)
    }

    /// A repo with one commit and a `v0.1.0` tag — what every test driving
    /// the real publish-only pipeline needs. The changelog stage aborts the
    /// run when the cwd resolves to no repository (`git tag --list` fails) or
    /// to a repository with no commits (`git log HEAD` fails), and the
    /// commit-less case is exactly the state [`HermeticRepoCwd::empty`]
    /// installs for its own callers.
    fn committed() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("README.md"), "hermetic fixture\n").unwrap();
        anodizer_core::test_helpers::init_git_repo(tmp.path());
        Self::enter(tmp)
    }

    fn enter(tmp: tempfile::TempDir) -> Self {
        let cwd = anodizer_core::test_helpers::CwdGuard::new(tmp.path()).unwrap();
        Self {
            _cwd: cwd,
            _tmp: tmp,
        }
    }
}

/// Run `body` with the process cwd swapped to an empty hermetic repo. Callers
/// must be `#[serial(cwd)]` — see [`HermeticRepoCwd`].
fn with_hermetic_git_cwd(body: impl FnOnce()) {
    let _repo = HermeticRepoCwd::empty();
    body();
}

/// Build the dry-run `Context` matching [`seed_valid_preserved_dist`]'s
/// commit/version so the preserved-context cross-checks pass.
fn preserved_dist_ctx(config: &anodizer_core::config::Config) -> anodizer_core::context::Context {
    use anodizer_core::context::{Context, ContextOptions};
    let mut ctx = Context::new(
        config.clone(),
        ContextOptions {
            dry_run: true,
            ..ContextOptions::default()
        },
    );
    ctx.template_vars_mut().set("FullCommit", "deadbeef");
    ctx.template_vars_mut().set("Version", "0.0.0");
    ctx.template_vars_mut().set("Tag", "v0.0.0");
    ctx
}

/// Each per-crate iteration owns its publish outcome: a leftover
/// `publish_report` / `publish_attempted` from a prior iteration (or
/// an outer run) would render the wrong publisher rows under the
/// next crate's Summary, re-gate the prior crate's failures, and
/// mislabel a skipped publish as "aborted before dispatch". The loop
/// must clear both at EVERY iteration top, not once before the loop.
///
/// Two-crate fixture: crate 'a' carries a minimal but valid empty
/// preserved dist, so iteration 1 runs the real publish-only
/// pipeline (`PublishStage::run` marks `publish_attempted` before
/// its guards). Crate 'b' has no subdir, so iteration 2 fails at
/// preserved-context discovery — AFTER its loop-top reset. A reset
/// hoisted above the loop would clear only the pre-seeded outer
/// state and leave iteration 1's outcome behind, failing the final
/// asserts. The test holds the reset's place inside the loop as well as
/// the clearing of the outer state.
#[test]
#[serial_test::serial(cwd)]
fn run_per_crate_resets_publish_outcome_each_iteration() {
    use anodizer_core::config::Config;
    use anodizer_core::publish_report::PublishReport;

    let _repo = HermeticRepoCwd::committed();
    let tmp = tempfile::tempdir().unwrap();
    let dist_base = tmp.path().join("dist");
    seed_valid_preserved_dist(&dist_base, "a");

    let config = Config {
        dist: dist_base.clone(),
        ..Config::default()
    };
    let mut ctx = preserved_dist_ctx(&config);
    // Pre-seed stale OUTER state as well: a loop-hoisted reset would
    // clear this much, so the distinguishing signal below stays
    // iteration 1's freshly-set outcome.
    ctx.set_publish_report(PublishReport::default());
    ctx.set_publish_attempted();

    let log = anodizer_core::log::StageLogger::new(
        "publish-only-reset-test",
        anodizer_core::log::Verbosity::Quiet,
    );
    let opts = RunOpts { dry_run: true };
    let err = run_per_crate(
        &mut ctx,
        &config,
        &log,
        opts,
        dist_base.clone(),
        vec!["a".to_string(), "b".to_string()],
    )
    .expect_err("iteration 2 must fail on the absent dist/b subdir");
    let chain = format!("{err:#}");
    assert!(
        chain.contains(&dist_base.join("b").display().to_string()),
        "iteration 1 must succeed and iteration 2 must be the failing one \
             (otherwise this test never observes the per-iteration reset); got: {chain}"
    );
    assert!(
        ctx.publish_report().is_none(),
        "iteration 1's publish_report must be cleared at iteration 2's top"
    );
    assert!(
        !ctx.publish_attempted(),
        "iteration 1's publish_attempted must be cleared at iteration 2's top"
    );
}

/// Vacuity guard for the reset test above: prove the fixture's
/// single successful iteration really exercises the
/// `set_publish_attempted` setter. If `PublishStage::run` ever stops
/// marking the attempt unconditionally (today it fires right after
/// the snapshot guard), the reset test would degrade into asserting
/// "still-cleared state stayed cleared" without noticing — this
/// assert catches that drift loudly.
#[test]
#[serial_test::serial(cwd)]
fn run_per_crate_pipeline_marks_publish_attempted() {
    use anodizer_core::config::Config;

    let _repo = HermeticRepoCwd::committed();
    let tmp = tempfile::tempdir().unwrap();
    let dist_base = tmp.path().join("dist");
    seed_valid_preserved_dist(&dist_base, "a");

    let config = Config {
        dist: dist_base.clone(),
        ..Config::default()
    };
    let mut ctx = preserved_dist_ctx(&config);
    let log = anodizer_core::log::StageLogger::new(
        "publish-only-vacuity-test",
        anodizer_core::log::Verbosity::Quiet,
    );
    let opts = RunOpts { dry_run: true };
    run_per_crate(
        &mut ctx,
        &config,
        &log,
        opts,
        dist_base,
        vec!["a".to_string()],
    )
    .expect("single valid-crate iteration must run the pipeline to completion");
    assert!(
        ctx.publish_attempted(),
        "the fixture's pipeline run must mark publish_attempted — \
             otherwise the reset test's distinguishing signal is gone"
    );
}

/// The root `after:` block is a GLOBAL hook lane: root `before:` and root
/// `always:` each fire exactly once per invocation, so root `after:` does
/// too. Publish-only's per-crate loop runs the post-pipeline once per
/// crate, and the root block used to fire from inside it — a workspace's
/// root `after:` hook ran N times for N crates, which nothing in the config
/// fields announce.
///
/// Tested in all three config modes, each through its real dispatch path:
/// single-crate takes the flat-dist `run`, and both workspace modes take
/// `run_per_crate` over two seeded crate subdirs (the only shape that can
/// multiply the lane). The hook appends one line per firing, so the
/// assertion counts firings rather than merely proving the block parsed.
///
/// `RunOpts::dry_run` is false while the `Context` stays dry-run: on these
/// paths `RunOpts::dry_run` gates only the hook runner, and every stage
/// reads `ctx.options.dry_run`, so the hooks really execute without any
/// stage reaching the network.
#[test]
#[cfg(unix)]
#[serial_test::serial(cwd)]
fn root_after_hooks_fire_once_per_run_in_every_config_mode() {
    use anodizer_core::config::{
        Config, CrateConfig, HookEntry, HooksConfig, StructuredHook, WorkspaceConfig,
    };

    let _repo = HermeticRepoCwd::committed();
    for (label, crate_specs) in [
        ("single-crate", vec![("app", "v{{ Version }}")]),
        (
            "lockstep",
            vec![("a", "v{{ Version }}"), ("b", "v{{ Version }}")],
        ),
        (
            "per-crate",
            vec![("a", "a-v{{ Version }}"), ("b", "b-v{{ Version }}")],
        ),
    ] {
        let flat = crate_specs.len() == 1;
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("after-firings.txt");
        let dist = tmp.path().join("dist");
        if flat {
            seed_valid_preserved_dist(tmp.path(), "dist");
        } else {
            for (name, _) in &crate_specs {
                seed_valid_preserved_dist(&dist, name);
            }
        }

        let crates: Vec<CrateConfig> = crate_specs
            .iter()
            .map(|(name, tag_template)| CrateConfig {
                name: (*name).to_string(),
                tag_template: Some((*tag_template).to_string()),
                ..Default::default()
            })
            .collect();
        let after = Some(HooksConfig {
            from_post: false,
            hooks: Some(vec![HookEntry::Structured(StructuredHook {
                cmd: format!("printf 'fired\\n' >> {}", out.display()),
                ..Default::default()
            })]),
            post: None,
        });
        let config = if flat {
            Config {
                dist: dist.clone(),
                after,
                crates,
                ..Default::default()
            }
        } else {
            Config {
                dist: dist.clone(),
                after,
                workspaces: Some(vec![WorkspaceConfig {
                    name: "ws".to_string(),
                    crates,
                    ..Default::default()
                }]),
                ..Default::default()
            }
        };

        let mut ctx = preserved_dist_ctx(&config);
        let log = anodizer_core::log::StageLogger::new(
            "root-after-cardinality-test",
            anodizer_core::log::Verbosity::Quiet,
        );
        let opts = RunOpts { dry_run: false };
        let result = if flat {
            run(&mut ctx, &config, &log, opts)
        } else {
            let order: Vec<String> = crate_specs
                .iter()
                .map(|(name, _)| (*name).to_string())
                .collect();
            run_per_crate(&mut ctx, &config, &log, opts, dist, order)
        };
        result.unwrap_or_else(|e| panic!("{label}: publish-only must succeed: {e:#}"));

        let fired = std::fs::read_to_string(&out).unwrap_or_default();
        assert_eq!(
            fired.lines().count(),
            1,
            "{label}: the root after: hook must fire exactly once per invocation \
             (pairing 1:1 with root before: / always:), got {fired:?}"
        );
    }
}

/// Build a crate config with a GitHub release block so a per-crate
/// dry-run iteration drives the release stage's `ReleaseURL`
/// derivation end-to-end.
fn released_crate_cfg(name: &str, tag_template: &str) -> anodizer_core::config::CrateConfig {
    anodizer_core::config::CrateConfig {
        name: name.to_string(),
        tag_template: Some(tag_template.to_string()),
        release: Some(anodizer_core::config::ReleaseConfig {
            github: Some(anodizer_core::config::ScmRepoConfig {
                owner: "acme".to_string(),
                name: "widget".to_string(),
                token: None,
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Workspace per-crate mode, end-to-end through the real publish-only
/// pipeline in dry-run: each crate's `dist/<crate>/metadata.json` must
/// carry that crate's OWN release URL (derived from its own per-crate
/// tag), not the prior iteration's. This is the file the action-side
/// `release-url` output reads via `.release_url`.
#[test]
#[serial_test::serial(cwd)]
fn run_per_crate_metadata_carries_per_crate_release_url() {
    use anodizer_core::config::Config;

    let _repo = HermeticRepoCwd::committed();
    let tmp = tempfile::tempdir().unwrap();
    let dist_base = tmp.path().join("dist");
    seed_valid_preserved_dist(&dist_base, "a");
    seed_valid_preserved_dist(&dist_base, "b");

    let config = Config {
        dist: dist_base.clone(),
        crates: vec![
            released_crate_cfg("a", "a-v{{ Version }}"),
            released_crate_cfg("b", "b-v{{ Version }}"),
        ],
        ..Config::default()
    };
    let mut ctx = preserved_dist_ctx(&config);
    // The changelog stage shells to git in the process cwd; skip it so
    // the test stays hermetic — the code under test is the release
    // stage's URL derivation and the per-crate metadata write it feeds.
    ctx.options.skip_stages = vec!["changelog".to_string()];
    let capture = anodizer_core::log::LogCapture::new();
    ctx.with_log_capture(capture.clone());

    let log = anodizer_core::log::StageLogger::new(
        "publish-only-release-url-test",
        anodizer_core::log::Verbosity::Quiet,
    );
    let opts = RunOpts { dry_run: true };
    run_per_crate(
        &mut ctx,
        &config,
        &log,
        opts,
        dist_base.clone(),
        vec!["a".to_string(), "b".to_string()],
    )
    .expect("both per-crate dry-run iterations must complete");

    // A dry-run reports the metadata write rather than performing it, so the
    // URL each crate's metadata.json WOULD carry is read from the derivation
    // that feeds it — `write_metadata_json` copies the `ReleaseURL` var
    // verbatim, and the release stage logs the value it derived per crate.
    let messages: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
    for name in ["a", "b"] {
        let expected_tag = format!("{name}-v0.0.0");
        let expected_url = format!("https://github.com/acme/widget/releases/tag/{expected_tag}");
        assert!(
            messages
                .iter()
                .any(|m| m.contains(&expected_url) && m.contains(&format!("crate '{name}'"))),
            "crate '{name}' must derive its OWN release URL '{expected_url}'; got: {messages:?}"
        );
        let would_write = dist_base.join(name).join("metadata.json");
        assert!(
            !would_write.exists(),
            "a dry-run must not write {}",
            would_write.display()
        );
    }
    assert!(
        ctx.template_vars().get("ReleaseURL").is_none(),
        "guard Drop must restore the caller's pre-loop (unset) ReleaseURL"
    );
}

/// `reset_scope_vars` must rewind `ReleaseURL` and every other
/// crate-scoped var (`Tag`, `ProjectName`, …) to the captured baseline at
/// every iteration top, and the guard's Drop must restore them for the
/// caller — otherwise a crate whose release stage never derives a URL
/// (skipped stage, no resolvable repo) or whose tag does not resolve
/// inherits the prior crate's values into its metadata.json / announce
/// templates.
#[test]
fn per_crate_overlay_guard_resets_release_url() {
    use anodizer_core::config::Config;
    use anodizer_core::context::{Context, ContextOptions};

    let mut ctx = Context::new(Config::default(), ContextOptions::default());
    assert!(ctx.template_vars().get("ReleaseURL").is_none());
    {
        let mut guard = PerCrateOverlayGuard::capture(&mut ctx);
        // Simulate iteration 1's release stage setting the var.
        guard
            .ctx_mut()
            .set_release_url("https://github.com/acme/widget/releases/tag/a-v0.0.0");
        guard.ctx_mut().template_vars_mut().set("Tag", "a-v0.0.0");
        guard
            .ctx_mut()
            .template_vars_mut()
            .set("PrefixedTag", "a-v0.0.0");
        // Iteration 2's loop-top reset must rewind to the unset baseline.
        guard.reset_scope_vars();
        for var in ["ReleaseURL", "Tag", "PrefixedTag"] {
            assert!(
                guard.ctx_mut().template_vars().get(var).is_none(),
                "loop-top reset must rewind {var} to the pre-loop baseline"
            );
        }
        guard.ctx_mut().template_vars_mut().set("Tag", "b-v0.0.0");
        guard
            .ctx_mut()
            .template_vars_mut()
            .set("PrefixedTag", "b-v0.0.0");
        // Iteration 2 sets its own URL; Drop must still restore the baseline.
        guard
            .ctx_mut()
            .set_release_url("https://github.com/acme/widget/releases/tag/b-v0.0.0");
    }
    assert!(
        ctx.template_vars().get("ReleaseURL").is_none(),
        "guard Drop must restore the caller's pre-loop (unset) ReleaseURL"
    );
}

/// `PerCrateOverlayGuard::Drop` must fire on unwind so a panic from
/// inside the iteration body (e.g. an `unwrap` deep in stage code,
/// a templating overflow, an `unreachable!()`) still rolls the
/// caller's `ctx` back to its pre-loop shape. The closure-then-
/// restore pattern this RAII guard replaces would skip the restore
/// on panic, leaking mid-iteration override values into any outer
/// `catch_unwind` boundary (test harnesses, embedding crates).
#[test]
fn per_crate_overlay_guard_restores_on_panic() {
    use anodizer_core::config::Config;
    use anodizer_core::context::{Context, ContextOptions};
    use std::panic::{AssertUnwindSafe, catch_unwind};

    let mut config = Config::default();
    let original_dist = std::path::PathBuf::from("/tmp/per-crate-guard-panic/dist");
    config.dist = original_dist.clone();
    let mut ctx = Context::new(config, ContextOptions::default());
    let original_selected = vec!["root-crate".to_string()];
    let original_skip = vec!["root-skip".to_string()];
    ctx.options.selected_crates = original_selected.clone();
    ctx.options.skip_stages = original_skip.clone();

    let result = catch_unwind(AssertUnwindSafe(|| {
        let mut guard = PerCrateOverlayGuard::capture(&mut ctx);
        // Simulate the per-iteration mutations the loop performs.
        let inner = guard.ctx_mut();
        inner.config.dist = std::path::PathBuf::from("/scratch/mid-iteration");
        inner.options.selected_crates = vec!["mid-iter-crate".to_string()];
        inner.options.skip_stages = vec!["mid-iter-skip".to_string()];
        // Panic before the guard would normally fall out of scope
        // at the end of the loop. The Drop impl must still fire.
        panic!("simulated mid-iteration panic");
    }));

    assert!(
        result.is_err(),
        "fixture must actually panic — otherwise the guard's restore would also \
             run via the happy path and the test would pass trivially"
    );
    assert_eq!(
        ctx.config.dist, original_dist,
        "Drop must restore ctx.config.dist on panic"
    );
    assert_eq!(
        ctx.options.selected_crates, original_selected,
        "Drop must restore ctx.options.selected_crates on panic"
    );
    assert_eq!(
        ctx.options.skip_stages, original_skip,
        "Drop must restore ctx.options.skip_stages on panic"
    );
}

/// Each per-crate iteration must apply its workspace overlay to a
/// clean baseline. `apply_workspace_overlay` overwrites `changelog` /
/// `signs` only when the workspace sets them and *appends* to `env`,
/// so without the guard's per-iteration `reset_overlay_fields` a value
/// set by workspace A would leak into workspace B (which leaves it
/// unset) and `env` would accumulate A's entries every iteration.
#[test]
fn per_crate_overlay_does_not_leak_across_workspaces() {
    use anodizer_core::config::{
        ChangelogConfig, Config, CrateConfig, HookEntry, HooksConfig, WorkspaceConfig,
    };
    use anodizer_core::context::{Context, ContextOptions};
    use anodizer_core::signing::SignConfig;

    fn ws(name: &str, set_overlay: bool) -> WorkspaceConfig {
        WorkspaceConfig {
            name: name.to_string(),
            crates: vec![CrateConfig {
                name: name.to_string(),
                ..CrateConfig::default()
            }],
            changelog: set_overlay.then(|| ChangelogConfig {
                format: Some(format!("{name}-format")),
                ..ChangelogConfig::default()
            }),
            signs: if set_overlay {
                vec![SignConfig {
                    id: Some(format!("{name}-sign")),
                    ..SignConfig::default()
                }]
            } else {
                Vec::new()
            },
            binary_signs: if set_overlay {
                vec![SignConfig {
                    id: Some(format!("{name}-binary-sign")),
                    ..SignConfig::default()
                }]
            } else {
                Vec::new()
            },
            before: set_overlay.then(|| HooksConfig {
                from_post: false,
                hooks: Some(vec![HookEntry::Simple(format!("{name}-before"))]),
                post: None,
            }),
            after: set_overlay.then(|| HooksConfig {
                from_post: false,
                hooks: Some(vec![HookEntry::Simple(format!("{name}-after"))]),
                post: None,
            }),
            env: set_overlay.then(|| vec![format!("{name}_KEY=1")]),
            ..WorkspaceConfig::default()
        }
    }

    // Baseline config carries no changelog/signs/env so any value
    // observed after the overlay came from the workspace, not the
    // top-level config.
    let mut ctx = Context::new(Config::default(), ContextOptions::default());
    let workspace_a = ws("alpha", /* set_overlay */ true);
    let workspace_b = ws("beta", /* set_overlay */ false);

    let mut guard = PerCrateOverlayGuard::capture(&mut ctx);

    // Iteration A: workspace alpha sets every overlay field.
    guard.reset_overlay_fields();
    crate::commands::helpers::apply_workspace_overlay(&mut guard.ctx_mut().config, &workspace_a);
    {
        let cfg = &guard.ctx_mut().config;
        assert_eq!(
            cfg.changelog.as_ref().and_then(|c| c.format.as_deref()),
            Some("alpha-format")
        );
        assert_eq!(cfg.signs.len(), 1);
        assert_eq!(cfg.binary_signs.len(), 1);
        assert!(
            !cfg.filled_from_defaults.contains("signs"),
            "the overlay drops the provenance record of a slice it replaced"
        );
        assert_eq!(
            cfg.before
                .as_ref()
                .and_then(|h| h.hooks.as_ref())
                .map(|v| v.as_slice()),
            Some([HookEntry::Simple("alpha-before".to_string())].as_slice())
        );
        assert_eq!(
            cfg.after
                .as_ref()
                .and_then(|h| h.hooks.as_ref())
                .map(|v| v.as_slice()),
            Some([HookEntry::Simple("alpha-after".to_string())].as_slice())
        );
        assert_eq!(
            cfg.env.as_deref(),
            Some(["alpha_KEY=1".to_string()].as_slice())
        );
    }

    // Iteration B: workspace beta leaves every overlay field unset, so
    // after the reset+overlay it must NOT inherit alpha's values, and
    // env must not have accumulated alpha's entry.
    guard.reset_overlay_fields();
    crate::commands::helpers::apply_workspace_overlay(&mut guard.ctx_mut().config, &workspace_b);
    {
        let cfg = &guard.ctx_mut().config;
        assert!(
            cfg.changelog.is_none(),
            "workspace B must not inherit A's changelog"
        );
        assert!(
            cfg.signs.is_empty(),
            "workspace B must not inherit A's signs"
        );
        assert!(
            cfg.binary_signs.is_empty(),
            "workspace B must not inherit A's binary_signs"
        );
        assert!(
            cfg.before.is_none(),
            "workspace B must not inherit A's before hooks"
        );
        assert!(
            cfg.after.is_none(),
            "workspace B must not inherit A's after hooks"
        );
        assert!(
            cfg.env.as_ref().map(|e| e.is_empty()).unwrap_or(true),
            "env must not accumulate A's entries into B's iteration: {:?}",
            cfg.env
        );
    }

    // Drop must rewind the overlay fields back to the empty baseline.
    drop(guard);
    assert!(ctx.config.changelog.is_none());
    assert!(ctx.config.signs.is_empty());
    assert!(ctx.config.binary_signs.is_empty());
    assert!(ctx.config.before.is_none());
    assert!(ctx.config.after.is_none());
    assert!(
        ctx.config
            .env
            .as_ref()
            .map(|e| e.is_empty())
            .unwrap_or(true)
    );
}

// per-crate Tag restore (the lockstep-workspace title/changelog bug)

mod per_crate_tag {
    use super::*;
    use anodizer_core::config::{Config, CrateConfig, WorkspaceConfig};
    use anodizer_core::context::{Context, ContextOptions};
    use anodizer_core::log::{StageLogger, Verbosity};
    use serial_test::serial;

    fn quiet_log() -> StageLogger {
        StageLogger::new("per-crate-tag-test", Verbosity::Quiet)
    }

    fn crate_cfg(name: &str, tag_template: &str) -> CrateConfig {
        CrateConfig {
            name: name.to_string(),
            tag_template: Some(tag_template.to_string()),
            ..CrateConfig::default()
        }
    }

    /// Build a config whose `crates` already hold the workspace's
    /// entries (the shape `apply_workspace_overlay` produces before
    /// `apply_per_crate_tag` runs).
    fn config_with_crates(crates: Vec<CrateConfig>) -> Config {
        Config {
            crates,
            ..Config::default()
        }
    }

    /// A lockstep workspace shares one `Version`; each crate's own
    /// `tag_template` must recover its own tag. cfgd's top-level
    /// crate templates `v{{ Version }}` → `v0.4.0`; cfgd-core
    /// templates `core-v{{ Version }}` → `core-v0.4.0`. Without the
    /// restore, both inherit whichever tag `resolve_git_context`
    /// resolved once at HEAD.
    #[test]
    #[serial(cwd)]
    fn restores_per_crate_tag_from_tag_template() {
        with_hermetic_git_cwd(|| {
            for (crate_name, tag_template, expect_tag) in [
                ("cfgd", "v{{ Version }}", "v0.4.0"),
                ("cfgd-core", "core-v{{ Version }}", "core-v0.4.0"),
                (
                    "cfgd-operator",
                    "operator-v{{ Version }}",
                    "operator-v0.4.0",
                ),
            ] {
                let config = config_with_crates(vec![crate_cfg(crate_name, tag_template)]);
                let mut ctx = Context::new(config.clone(), ContextOptions::default());
                ctx.template_vars_mut().set("Version", "0.4.0");
                // The global, HEAD-derived tag every iteration would
                // otherwise carry.
                ctx.template_vars_mut().set("Tag", "core-v0.4.0");

                apply_per_crate_tag(&mut ctx, &config, crate_name, &quiet_log());

                assert_eq!(
                    ctx.template_vars().get("Tag").map(String::as_str),
                    Some(expect_tag),
                    "crate '{crate_name}' must carry its own tag, not the global HEAD tag",
                );
            }
        });
    }

    /// An UNSET `tag_template` in a `{name}-v`-convention per-crate
    /// workspace must re-anchor `Tag` onto the crate's OWN family, not
    /// the repo-level bare `v{version}` (`tag_family_template()`'s
    /// built-in default — correct for lockstep/single, wrong family
    /// here).
    #[test]
    #[serial(cwd)]
    fn unset_tag_template_resolves_name_v_convention_not_bare_v() {
        with_hermetic_git_cwd(|| {
            let config = config_with_crates(vec![CrateConfig {
                name: "widget".to_string(),
                tag_template: None,
                ..CrateConfig::default()
            }]);
            let mut ctx = Context::new(config.clone(), ContextOptions::default());
            ctx.template_vars_mut().set("Version", "0.4.0");
            // The global HEAD-resolved tag from a sibling crate, which
            // the per-crate re-anchor must overwrite.
            ctx.template_vars_mut().set("Tag", "core-v0.4.0");

            apply_per_crate_tag(&mut ctx, &config, "widget", &quiet_log());

            assert_eq!(
                ctx.template_vars().get("Tag").map(String::as_str),
                Some("widget-v0.4.0"),
                "an UNSET tag_template must resolve the crate's own \
                     {{name}}-v convention family, not the repo-level bare-v \
                     built-in default",
            );
        });
    }

    /// Write a minimal preserved `context.json` recording only the
    /// `version`, under `<base>/<crate>/context.json`. Returns the
    /// per-crate dist subdir.
    fn write_preserved_version(base: &Path, crate_name: &str, version: &str) -> std::path::PathBuf {
        let crate_dist = base.join(crate_name);
        std::fs::create_dir_all(&crate_dist).unwrap();
        std::fs::write(
            crate_dist.join("context.json"),
            format!(r#"{{"version":"{version}","commit":"deadbeefcafe"}}"#),
        )
        .unwrap();
        crate_dist
    }

    /// Workspace per-crate INDEPENDENT-version mode: each crate's
    /// preserved manifest carries its OWN version, so the per-crate
    /// tag (and any version-templated artifact name / release title)
    /// must render against that crate's version, NOT the single
    /// HEAD-resolved global version. cfgd-core preserved at 0.5.1 and
    /// cfgd preserved at 0.4.0 — re-anchoring `Version` before the tag
    /// render recovers `core-v0.5.1` / `v0.4.0`. Without the
    /// `apply_per_crate_version` re-anchor, both render against the
    /// global `0.4.0` and the wrong crate gets a mis-tagged release.
    #[test]
    #[serial(cwd)]
    fn independent_version_workspace_renders_per_crate_version() {
        with_hermetic_git_cwd(|| {
            let tmp = tempfile::tempdir().unwrap();
            let dist = tmp.path().join("dist");

            let cases = [
                ("cfgd", "v{{ Version }}", "0.4.0", "v0.4.0"),
                ("cfgd-core", "core-v{{ Version }}", "0.5.1", "core-v0.5.1"),
            ];
            for (crate_name, tag_template, preserved_version, expect_tag) in cases {
                let crate_dist = write_preserved_version(&dist, crate_name, preserved_version);
                let config = config_with_crates(vec![crate_cfg(crate_name, tag_template)]);
                let mut ctx = Context::new(config.clone(), ContextOptions::default());
                // The single HEAD-resolved global version every
                // iteration would otherwise inherit.
                ctx.template_vars_mut().set("Version", "0.4.0");
                ctx.template_vars_mut().set("Tag", "v0.4.0");

                apply_per_crate_version(&mut ctx, &crate_dist, crate_name, &quiet_log());
                assert_eq!(
                    ctx.template_vars().get("Version").map(String::as_str),
                    Some(preserved_version),
                    "crate '{crate_name}' must carry its own preserved Version",
                );

                apply_per_crate_tag(&mut ctx, &config, crate_name, &quiet_log());
                assert_eq!(
                    ctx.template_vars().get("Tag").map(String::as_str),
                    Some(expect_tag),
                    "crate '{crate_name}' tag must render against its own preserved version",
                );
            }
        });
    }

    /// Write a minimal preserved `context.json` that records NO
    /// `version` (only a commit), under `<base>/<crate>/context.json`.
    /// Mirrors a preserved dist whose manifest predates the version
    /// field or was hand-written without it — the case where
    /// `apply_per_crate_version` early-returns.
    fn write_preserved_no_version(base: &Path, crate_name: &str) -> std::path::PathBuf {
        let crate_dist = base.join(crate_name);
        std::fs::create_dir_all(&crate_dist).unwrap();
        std::fs::write(
            crate_dist.join("context.json"),
            r#"{"version":"","commit":"deadbeefcafe"}"#,
        )
        .unwrap();
        crate_dist
    }

    /// Per-crate iteration must rewind the version-derived vars to the
    /// pre-loop baseline at the START of each iteration, mirroring the
    /// `baseline_skip_stages` reset. `apply_per_crate_version`
    /// early-returns (leaves the vars untouched) when a crate's
    /// preserved manifest records no version; without the per-iteration
    /// reset, crate 2 (no preserved version) would inherit crate 1's
    /// re-anchored version and render its tag against the WRONG value.
    ///
    /// Drives the real loop shape: capture the guard, then per crate
    /// `reset_scope_vars()` → `apply_per_crate_version`. Crate 1
    /// preserves 0.5.1; crate 2 preserves no version and must fall back
    /// to the pre-loop baseline (0.4.0), NOT inherit crate 1's 0.5.1.
    #[test]
    fn per_iteration_reset_prevents_version_bleed_when_next_crate_lacks_version() {
        let tmp = tempfile::tempdir().unwrap();
        let dist = tmp.path().join("dist");
        let crate1_dist = write_preserved_version(&dist, "cfgd-core", "0.5.1");
        let crate2_dist = write_preserved_no_version(&dist, "cfgd");

        let mut ctx = Context::new(Config::default(), ContextOptions::default());
        // The single HEAD-resolved baseline every iteration rewinds to.
        ctx.template_vars_mut().set("Version", "0.4.0");
        ctx.template_vars_mut().set("Major", "0");
        ctx.template_vars_mut().set("Minor", "4");
        ctx.template_vars_mut().set("Patch", "0");

        let mut guard = PerCrateOverlayGuard::capture(&mut ctx);

        // Iteration 1: crate with a preserved version re-anchors to it.
        guard.reset_scope_vars();
        apply_per_crate_version(guard.ctx_mut(), &crate1_dist, "cfgd-core", &quiet_log());
        assert_eq!(
            guard
                .ctx_mut()
                .template_vars()
                .get("Version")
                .map(String::as_str),
            Some("0.5.1"),
            "crate 1 must re-anchor to its own preserved version",
        );

        // Iteration 2: crate WITHOUT a preserved version. The
        // per-iteration reset must rewind to the baseline before the
        // early-returning `apply_per_crate_version`, so the vars are the
        // pre-loop 0.4.0 — NOT crate 1's leaked 0.5.1.
        guard.reset_scope_vars();
        apply_per_crate_version(guard.ctx_mut(), &crate2_dist, "cfgd", &quiet_log());
        let vars = guard.ctx_mut();
        assert_eq!(
            vars.template_vars().get("Version").map(String::as_str),
            Some("0.4.0"),
            "crate 2 (no preserved version) must fall back to the pre-loop \
                 baseline, NOT inherit crate 1's re-anchored version",
        );
        assert_eq!(
            vars.template_vars().get("Major").map(String::as_str),
            Some("0"),
            "derived Major must also rewind to baseline, not crate 1's",
        );
    }

    /// A preserved version with prerelease + build metadata must
    /// populate the derived vars (`Major`/`Minor`/`Patch`/
    /// `Prerelease`/`BuildMetadata`) so version-templated names that
    /// reference them render with the per-crate values too.
    #[test]
    fn apply_per_crate_version_populates_derived_vars() {
        let tmp = tempfile::tempdir().unwrap();
        let crate_dist = write_preserved_version(tmp.path(), "cfgd", "1.2.3-rc.1+build.7");
        let mut ctx = Context::new(Config::default(), ContextOptions::default());

        apply_per_crate_version(&mut ctx, &crate_dist, "cfgd", &quiet_log());

        let v = ctx.template_vars();
        assert_eq!(
            v.get("Version").map(String::as_str),
            Some("1.2.3-rc.1+build.7")
        );
        assert_eq!(v.get("RawVersion").map(String::as_str), Some("1.2.3"));
        assert_eq!(v.get("Major").map(String::as_str), Some("1"));
        assert_eq!(v.get("Minor").map(String::as_str), Some("2"));
        assert_eq!(v.get("Patch").map(String::as_str), Some("3"));
        assert_eq!(v.get("Prerelease").map(String::as_str), Some("rc.1"));
        assert_eq!(v.get("BuildMetadata").map(String::as_str), Some("build.7"));
    }

    /// A missing preserved manifest (or a non-semver version) leaves
    /// the upstream `Version` untouched rather than blanking it.
    #[test]
    fn apply_per_crate_version_missing_manifest_leaves_version() {
        let tmp = tempfile::tempdir().unwrap();
        let mut ctx = Context::new(Config::default(), ContextOptions::default());
        ctx.template_vars_mut().set("Version", "9.9.9");

        apply_per_crate_version(
            &mut ctx,
            &tmp.path().join("absent-crate"),
            "absent-crate",
            &quiet_log(),
        );

        assert_eq!(
            ctx.template_vars().get("Version").map(String::as_str),
            Some("9.9.9"),
            "a missing preserved manifest must not clobber the upstream Version",
        );
    }

    /// The overlay guard must snapshot the pre-loop version-derived
    /// vars and restore them on drop so the per-iteration re-anchor
    /// never leaks into the caller's context.
    #[test]
    fn overlay_guard_restores_version_vars() {
        let mut ctx = Context::new(Config::default(), ContextOptions::default());
        ctx.template_vars_mut().set("Version", "0.4.0");
        ctx.template_vars_mut().set("Major", "0");

        {
            let mut guard = PerCrateOverlayGuard::capture(&mut ctx);
            let inner = guard.ctx_mut();
            inner.template_vars_mut().set("Version", "0.5.1");
            inner.template_vars_mut().set("Major", "9");
        }

        assert_eq!(
            ctx.template_vars().get("Version").map(String::as_str),
            Some("0.4.0"),
            "Drop must restore the caller's Version",
        );
        assert_eq!(
            ctx.template_vars().get("Major").map(String::as_str),
            Some("0"),
            "Drop must restore the caller's Major",
        );
    }

    /// The crate may live in `config.workspaces` rather than the
    /// top-level `crates` list (e.g. when the caller passes the
    /// original config rather than the overlaid one). The lookup
    /// must fall back to the workspace list.
    #[test]
    #[serial(cwd)]
    fn finds_tag_template_in_workspace_fallback() {
        with_hermetic_git_cwd(|| {
            let config = Config {
                workspaces: Some(vec![WorkspaceConfig {
                    name: "cfgd".to_string(),
                    crates: vec![crate_cfg("cfgd", "v{{ Version }}")],
                    ..WorkspaceConfig::default()
                }]),
                ..Config::default()
            };
            let mut ctx = Context::new(config.clone(), ContextOptions::default());
            ctx.template_vars_mut().set("Version", "0.4.0");
            ctx.template_vars_mut().set("Tag", "core-v0.4.0");

            apply_per_crate_tag(&mut ctx, &config, "cfgd", &quiet_log());

            assert_eq!(
                ctx.template_vars().get("Tag").map(String::as_str),
                Some("v0.4.0"),
                "workspace-list fallback must resolve the crate's tag_template",
            );
        });
    }

    /// A crate with no matching config / empty `tag_template` leaves
    /// the upstream tag untouched rather than blanking it.
    #[test]
    fn missing_tag_template_leaves_tag_untouched() {
        let config = config_with_crates(vec![crate_cfg("known", "v{{ Version }}")]);
        let mut ctx = Context::new(config.clone(), ContextOptions::default());
        ctx.template_vars_mut().set("Version", "0.4.0");
        ctx.template_vars_mut().set("Tag", "v0.4.0");

        apply_per_crate_tag(&mut ctx, &config, "unknown-crate", &quiet_log());

        assert_eq!(
            ctx.template_vars().get("Tag").map(String::as_str),
            Some("v0.4.0"),
            "an unmatched crate must not clobber the existing Tag",
        );
    }

    /// The overlay guard must snapshot the pre-loop `Tag` /
    /// `PreviousTag` and restore them on drop so the per-iteration
    /// re-derivation never leaks into the caller's context.
    #[test]
    fn overlay_guard_restores_tag_and_previous_tag() {
        let config = Config {
            dist: std::path::PathBuf::from("/tmp/per-crate-guard-tag/dist"),
            ..Config::default()
        };
        let mut ctx = Context::new(config, ContextOptions::default());
        ctx.template_vars_mut().set("Tag", "v0.4.0");
        ctx.template_vars_mut().set("PreviousTag", "v0.3.0");

        {
            let mut guard = PerCrateOverlayGuard::capture(&mut ctx);
            let inner = guard.ctx_mut();
            inner.template_vars_mut().set("Tag", "core-v0.4.0");
            inner.template_vars_mut().set("PreviousTag", "core-v0.3.0");
        }

        assert_eq!(
            ctx.template_vars().get("Tag").map(String::as_str),
            Some("v0.4.0"),
            "Drop must restore the caller's Tag",
        );
        assert_eq!(
            ctx.template_vars().get("PreviousTag").map(String::as_str),
            Some("v0.3.0"),
            "Drop must restore the caller's PreviousTag",
        );
    }

    /// `write_metadata_json` must write `metadata.json` under
    /// `ctx.config.dist` (the per-crate subdir the loop re-anchored
    /// to), NOT the flat `config.dist` the `config` param still
    /// carries. The release stage's existence gate reads
    /// `ctx.config.dist/metadata.json`; writing to the flat root
    /// would leave that gate looking at a missing file and bail
    /// before the draft→published PATCH.
    ///
    /// This mirrors the real `run_per_crate` / `run_one_crate_dist`
    /// call shape: `config.dist` is the workspace-root dist, while
    /// `ctx.config.dist` was re-anchored onto `dist/<crate>/`. Asserts
    /// the file materializes under `ctx.config.dist` and NOT under
    /// the flat root — fails against the pre-fix code that derived the
    /// dir from the `config` param.
    #[test]
    fn write_metadata_json_materializes_per_crate_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        let flat_dist = tmp.path().join("dist");
        let crate_dist = flat_dist.join("cfgd-core");

        // `config` carries the FLAT dist root (what the loop threads
        // through unchanged), `ctx.config.dist` the per-crate subdir.
        let config = Config {
            project_name: "cfgd".to_string(),
            dist: flat_dist.clone(),
            crates: vec![crate_cfg("cfgd-core", "core-v{{ Version }}")],
            ..Config::default()
        };
        let ctx_config = Config {
            dist: crate_dist.clone(),
            ..config.clone()
        };
        let mut ctx = Context::new(ctx_config, ContextOptions::default());
        ctx.template_vars_mut().set("Version", "0.4.0");
        ctx.template_vars_mut().set("Tag", "core-v0.4.0");
        ctx.template_vars_mut().set("FullCommit", "deadbeef");
        ctx.set_release_url("https://github.com/acme/cfgd/releases/tag/core-v0.4.0");

        let path =
            crate::commands::helpers::write_metadata_json(&ctx, &config, &quiet_log()).unwrap();

        assert_eq!(
            path,
            crate_dist.join("metadata.json"),
            "metadata.json must land under ctx.config.dist (per-crate subdir)",
        );
        assert!(
            path.exists(),
            "metadata.json must exist for the release upload"
        );
        assert!(
            !flat_dist.join("metadata.json").exists(),
            "metadata.json must NOT land at the flat root (where the release \
                 stage never looks in per-crate mode)",
        );
        let body = std::fs::read_to_string(&path).unwrap();
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            json["tag"], "core-v0.4.0",
            "metadata must carry the per-crate tag"
        );
        assert_eq!(json["version"], "0.4.0");
        assert_eq!(json["project_name"], "cfgd");
        assert_eq!(
            json["release_url"], "https://github.com/acme/cfgd/releases/tag/core-v0.4.0",
            "per-crate metadata must carry this crate's own release URL \
                 (the action-side `release-url` output reads `.release_url`)"
        );
    }
}

// --crate dispatch: per-crate-subdir layout awareness

fn subdir_test_log() -> StageLogger {
    StageLogger::new("subdir-test", anodizer_core::log::Verbosity::Quiet)
}

#[test]
fn crate_subdir_has_manifest_detects_context_json() {
    let tmp = tempfile::tempdir().unwrap();
    let sub = tmp.path().join("cfgd");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join("context.json"), "{}").unwrap();
    assert!(
        crate_subdir_has_manifest(tmp.path(), "cfgd", &subdir_test_log()),
        "a subdir with context.json must be recognized",
    );
}

#[test]
fn crate_subdir_has_manifest_detects_sharded_context() {
    let tmp = tempfile::tempdir().unwrap();
    let sub = tmp.path().join("cfgd");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join("context-linux.json"), "{}").unwrap();
    assert!(
        crate_subdir_has_manifest(tmp.path(), "cfgd", &subdir_test_log()),
        "a subdir with a sharded context-<shard>.json must be recognized",
    );
}

#[test]
fn crate_subdir_has_manifest_false_for_flat_layout() {
    let tmp = tempfile::tempdir().unwrap();
    // Flat layout: manifest at the root, no per-crate subdir.
    std::fs::write(tmp.path().join("context.json"), "{}").unwrap();
    assert!(
        !crate_subdir_has_manifest(tmp.path(), "cfgd", &subdir_test_log()),
        "absence of dist/<crate>/ must fall back to flat (returns false)",
    );
}

// per-crate before / after lifecycle hooks

use anodizer_core::config::{CrateConfig, HookEntry, HooksConfig};
use anodizer_core::context::ContextOptions;

fn crate_with_lifecycle(name: &str, before: Option<&str>, after: Option<&str>) -> CrateConfig {
    let mk = |cmd: &str| HooksConfig {
        from_post: false,
        hooks: Some(vec![HookEntry::Simple(cmd.to_string())]),
        post: None,
    };
    CrateConfig {
        name: name.to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        before: before.map(mk),
        after: after.map(mk),
        ..Default::default()
    }
}

/// The crate `after:` lane a publish run fires renders in the crate's own
/// scope: its `CrateName` and the run's `Version` in a snapshot.
#[test]
fn the_publish_run_crate_after_lane_renders_in_the_crates_scope() {
    use anodizer_core::hooks::{CrateLifecycleKind, run_crate_lifecycle_lane};
    use anodizer_core::test_helpers::shell_script::HookShell;
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("lifecycle.txt");
    let shell = HookShell::on_this_host();

    let config = Config {
        crates: vec![crate_with_lifecycle(
            "foo",
            None,
            Some(&shell.append_line("after [{{ CrateName }}] {{ Version }}", &out)),
        )],
        ..Default::default()
    };
    let opts = ContextOptions {
        snapshot: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);
    ctx.template_vars_mut().set("Version", "3.4.5");
    let log = StageLogger::new("test", anodizer_core::log::Verbosity::Normal);

    let only = vec!["foo".to_string()];
    run_crate_lifecycle_lane(
        &mut ctx,
        CrateLifecycleKind::After,
        Some(&only),
        false,
        &log,
    )
    .expect("after hook runs");

    assert_eq!(
        anodizer_core::test_helpers::shell_script::read_output(&out).unwrap(),
        "after [foo] 3.4.5\n"
    );
}

/// `--skip=after` suppresses the crate lane, a crate with no block is a
/// no-op, and a crate outside `only` does not fire.
#[test]
fn the_crate_after_lane_honors_skip_absent_block_and_only() {
    use anodizer_core::hooks::{CrateLifecycleKind, run_crate_lifecycle_lane};
    use anodizer_core::test_helpers::shell_script::HookShell;
    let shell = HookShell::on_this_host();
    let log = StageLogger::new("test", anodizer_core::log::Verbosity::Normal);
    let failing = || Config {
        crates: vec![
            crate_with_lifecycle("foo", None, Some(&shell.fail(""))),
            crate_with_lifecycle("bar", None, None),
        ],
        ..Default::default()
    };
    let skip = ContextOptions {
        skip_stages: vec!["after".to_string()],
        snapshot: true,
        ..Default::default()
    };
    let mut ctx = Context::new(failing(), skip);
    run_crate_lifecycle_lane(&mut ctx, CrateLifecycleKind::After, None, false, &log)
        .expect("--skip=after must prevent the hook from spawning");

    let snapshot = ContextOptions {
        snapshot: true,
        ..Default::default()
    };
    let mut ctx = Context::new(failing(), snapshot);
    let bar = vec!["bar".to_string(), "ghost".to_string()];
    run_crate_lifecycle_lane(&mut ctx, CrateLifecycleKind::After, Some(&bar), false, &log)
        .expect("a crate outside `only` and a crate with no block fire nothing");
    run_crate_lifecycle_lane(&mut ctx, CrateLifecycleKind::After, None, false, &log)
        .expect_err("the failing hook of a selected crate runs");
}

/// A workspace that declares `signs:` drops the `defaults:` provenance
/// record of the slice it replaced, and the next workspace — which left
/// `signs:` unset and runs on the `defaults:`-filled slice — must get that
/// record back. Without the rewind it reads as a block the operator wrote,
/// which is what `check config` names in its diagnostics.
#[test]
fn the_defaults_provenance_record_is_rewound_between_workspaces() {
    use anodizer_core::config::{Config, CrateConfig, WorkspaceConfig};
    use anodizer_core::context::{Context, ContextOptions};
    use anodizer_core::signing::SignConfig;

    let mut config = Config {
        signs: vec![SignConfig {
            id: Some("from-defaults".to_string()),
            ..SignConfig::default()
        }],
        ..Config::default()
    };
    config.filled_from_defaults.insert("signs");
    let mut ctx = Context::new(config, ContextOptions::default());

    let workspace_a = WorkspaceConfig {
        name: "alpha".to_string(),
        crates: vec![CrateConfig {
            name: "alpha".to_string(),
            ..CrateConfig::default()
        }],
        signs: vec![SignConfig {
            id: Some("alpha-sign".to_string()),
            ..SignConfig::default()
        }],
        ..WorkspaceConfig::default()
    };
    let workspace_b = WorkspaceConfig {
        name: "beta".to_string(),
        crates: vec![CrateConfig {
            name: "beta".to_string(),
            ..CrateConfig::default()
        }],
        ..WorkspaceConfig::default()
    };

    let mut guard = PerCrateOverlayGuard::capture(&mut ctx);

    guard.reset_overlay_fields();
    crate::commands::helpers::apply_workspace_overlay(&mut guard.ctx_mut().config, &workspace_a);
    assert!(
        !guard
            .ctx_mut()
            .config
            .filled_from_defaults
            .contains("signs"),
        "alpha wrote its own slice, so the record no longer describes it"
    );

    guard.reset_overlay_fields();
    crate::commands::helpers::apply_workspace_overlay(&mut guard.ctx_mut().config, &workspace_b);
    let cfg = &guard.ctx_mut().config;
    assert_eq!(
        cfg.signs.first().and_then(|s| s.id.as_deref()),
        Some("from-defaults"),
        "beta runs on the defaults-filled slice"
    );
    assert!(
        cfg.filled_from_defaults.contains("signs"),
        "beta must not inherit alpha's dropped provenance record"
    );

    drop(guard);
    assert!(ctx.config.filled_from_defaults.contains("signs"));
}

/// The opening quote of a raw string starting at `index`, with the number of
/// `#` between the `r` and it, or `None` when no raw string starts there.
///
/// `r` / `br` followed by any run of `#` and a quote, and not itself the tail
/// of an identifier — `for "x"` opens an ordinary string, not a raw one.
fn raw_string_start(chars: &[char], index: usize) -> Option<(usize, usize)> {
    if index > 0 && (chars[index - 1].is_alphanumeric() || chars[index - 1] == '_') {
        return None;
    }
    let mut cursor = index;
    if chars.get(cursor) == Some(&'b') {
        cursor += 1;
    }
    if chars.get(cursor) != Some(&'r') {
        return None;
    }
    cursor += 1;
    let hashes = chars[cursor..].iter().take_while(|c| **c == '#').count();
    cursor += hashes;
    (chars.get(cursor) == Some(&'"')).then_some((cursor, hashes))
}

/// A function body reduced to the text a structural scan may read: the
/// signature dropped at the opening brace, `//` and `/* */` comment text
/// removed, string-literal content emptied, and char literals dropped.
///
/// Dropping one LINE would keep a wrapped signature's parameters, and a
/// comment or a literal holding the word being searched for is prose, not a
/// use of the binding. A `'"'` read as the start of a string would swallow
/// the rest of the body and leave the scan passing over nothing.
///
/// Newlines inside a literal or a block comment are kept, so a line the scan
/// reports is the line the reader opens — a line continuation (`\` then a
/// newline) included.
fn scannable_code(body: &str) -> String {
    let body = body.split_once('{').map_or("", |(_, rest)| rest);
    let chars: Vec<char> = body.chars().collect();
    let mut out = String::with_capacity(body.len());
    let mut index = 0;
    while index < chars.len() {
        // A raw string carries no escapes, so its `\` is content and its
        // closing quote is the one carrying as many `#` as opened it. Read as
        // an ordinary string, `r"a\"` swallows the rest of the body.
        if let Some((quote, hashes)) = raw_string_start(&chars, index) {
            out.push('"');
            index = quote + 1;
            while index < chars.len() {
                if chars[index] == '"'
                    && chars[index + 1..]
                        .iter()
                        .take(hashes)
                        .filter(|c| **c == '#')
                        .count()
                        == hashes
                {
                    index += 1 + hashes;
                    break;
                }
                if chars[index] == '\n' {
                    out.push('\n');
                }
                index += 1;
            }
            out.push('"');
            continue;
        }
        match chars[index] {
            '"' => {
                out.push('"');
                index += 1;
                while index < chars.len() && chars[index] != '"' {
                    if chars[index] == '\\' {
                        index += 1;
                        if chars.get(index) == Some(&'\n') {
                            out.push('\n');
                        }
                    } else if chars[index] == '\n' {
                        out.push('\n');
                    }
                    index += 1;
                }
                out.push('"');
                index += 1;
            }
            '/' if chars.get(index + 1) == Some(&'/') => {
                while index < chars.len() && chars[index] != '\n' {
                    index += 1;
                }
            }
            // Rust block comments nest, so the first `*/` closes only the
            // innermost one. Stopping there would leave the outer comment's
            // tail read as code.
            '/' if chars.get(index + 1) == Some(&'*') => {
                index += 2;
                let mut depth = 1usize;
                while index < chars.len() && depth > 0 {
                    if chars[index] == '\n' {
                        out.push('\n');
                    }
                    if chars[index] == '/' && chars.get(index + 1) == Some(&'*') {
                        depth += 1;
                        index += 2;
                        continue;
                    }
                    if chars[index] == '*' && chars.get(index + 1) == Some(&'/') {
                        depth -= 1;
                        index += 2;
                        continue;
                    }
                    index += 1;
                }
            }
            // A `'` opens a char literal only when an escape or a single
            // character closes it; `&'a str` and `'static` are lifetimes and
            // carry no closing quote to look for.
            '\'' if chars.get(index + 1) == Some(&'\\') || chars.get(index + 2) == Some(&'\'') => {
                index += 1;
                while index < chars.len() {
                    if chars[index] == '\\' {
                        index += 1;
                    } else if chars[index] == '\'' {
                        break;
                    }
                    index += 1;
                }
                index += 1;
            }
            other => {
                out.push(other);
                index += 1;
            }
        }
    }
    out
}

/// Whether every use of the `config` binding past `body`'s signature line
/// names a field, returning the offending line otherwise.
///
/// An allowlist rather than a list of rebinding spellings: a mutation handed
/// to a helper (`apply_env_overlay(config, ws)`) carries no `&mut` token and
/// no `= config;`, so only "always followed by `.`" catches every way the
/// binding can leave the scan's sight.
fn every_config_use_names_a_field(body: &str) -> Result<(), String> {
    let body = scannable_code(body);
    let body = body.as_str();
    let ident = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    for (index, _) in body.match_indices("config") {
        let bytes = body.as_bytes();
        let joined = (index > 0 && ident(bytes[index - 1]))
            || bytes
                .get(index + "config".len())
                .copied()
                .is_some_and(ident);
        if joined {
            continue;
        }
        if bytes.get(index + "config".len()) != Some(&b'.') {
            return Err(body[index..].lines().next().unwrap_or_default().to_string());
        }
    }
    Ok(())
}

/// The allowlist sees a mutation no rebinding spelling would have caught.
#[test]
fn a_config_handed_to_a_helper_fails_the_overlay_walk() {
    let accepted = "fn apply_workspace_overlay(config: &mut Config, ws: &WorkspaceConfig) {
    config.crates = ws.crates.clone();
    let merged = config.env.get_or_insert_with(Vec::new);
    let sign_config = merged.len();
    let _ = sign_config;
}";
    assert_eq!(every_config_use_names_a_field(accepted), Ok(()));

    // A wrapped signature, a comment and a string literal all carry the word
    // without using the binding.
    let commented = "fn apply_workspace_overlay(
    config: &mut Config,
    ws: &WorkspaceConfig,
) {
    // the workspace config replaces the top-level one
    config.crates = ws.crates.clone();
    let label = \"config\";
    let _ = label;
}";
    assert_eq!(every_config_use_names_a_field(commented), Ok(()));

    // A block comment carries the word, a `'"'` char literal carries a quote
    // that would open a string and swallow every use after it, and a lifetime
    // carries a quote that closes nothing.
    let lexed = "fn apply_workspace_overlay(config: &mut Config) {
    /* the workspace config replaces
       the top-level one */
    let quote = '\"';
    let _: &'static str = \"config\";
    let _ = quote;
    config.crates = ws.crates.clone();
}";
    assert_eq!(every_config_use_names_a_field(lexed), Ok(()));

    // A raw string holds no escapes and can carry a quote of its own, a
    // block comment nests, and a line continuation keeps its newline so a
    // reported line number stays the reader's line number.
    let raw = "fn apply_workspace_overlay(config: &mut Config) {
    let pattern = r\"config\\\\\";
    let quoted = r#\"say \"config\" loudly\"#;
    /* outer /* inner */ the config survives */
    let wrapped = \"first \\\n        second config\";
    let _ = (pattern, quoted, wrapped);
    config.crates = ws.crates.clone();
}";
    assert_eq!(every_config_use_names_a_field(raw), Ok(()));
    assert_eq!(
        scannable_code(raw).matches('\n').count(),
        raw.matches('\n').count(),
        "every newline survives the lexer: {}",
        scannable_code(raw)
    );

    for rejected in [
        "fn f(config: &mut Config) {\n    apply_env_overlay(config, ws);\n}",
        "fn f(config: &mut Config) {\n    let c = &mut *config;\n}",
        "fn f(config: &mut Config) {\n    let c = config;\n}",
        // The quote must not open a string that hides the handoff below it.
        "fn f(config: &mut Config) {\n    let q = '\"';\n    apply_env_overlay(config, ws);\n}",
        // A `\\` is content inside a raw string, so the quote after it still
        // closes the literal rather than swallowing the handoff below.
        "fn f(config: &mut Config) {\n    let re = r\"a\\\\\";\n    apply_env_overlay(config, ws);\n}",
        // The outer block comment ends at the SECOND `*/`.
        "fn f(config: &mut Config) {\n    /* a /* b */ c */\n    apply_env_overlay(config, ws);\n}",
    ] {
        assert!(
            every_config_use_names_a_field(rejected).is_err(),
            "the scan must refuse: {rejected}"
        );
    }
}

/// Every `config` field `apply_workspace_overlay` mutates is restored by
/// `OverlayFields::restore_into`.
///
/// The two functions sit in different modules and nothing else couples
/// them, so a mutation added to the overlay leaks across per-crate
/// iterations until someone remembers the rewind. `filled_from_defaults`
/// did exactly that.
///
/// The scan reads `config.<field>` text, which cannot tell a read from a
/// write: a plain `if config.dist.is_some()` in the overlay would demand a
/// restore entry it does not need. Add the field to `restore_into` or spell
/// the read through a local — never a bogus restore. A mutation reached any
/// other way is invisible to the scan, so the overlay is held to naming a
/// field on every use of the binding ([`every_config_use_names_a_field`]).
#[test]
fn every_overlay_mutation_is_rewound_by_the_guard() {
    use anodizer_core::test_helpers::test_sources::{function_bodies, production_half};

    let body = |relative: &str, name: &str| -> String {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/").to_string() + relative;
        let src = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path}: {e}"));
        function_bodies(production_half(&src))
            .into_iter()
            .find(|b| b.lines().next().is_some_and(|l| l.contains(name)))
            .unwrap_or_else(|| panic!("no `{name}` body in {path}"))
    };

    let overlay = body(
        "src/commands/helpers/workspace.rs",
        "fn apply_workspace_overlay(",
    );
    let restore = body(
        "src/commands/release/publish_only/per_crate.rs",
        "fn restore_into(",
    );

    // A method the overlay calls on the config, with the field it writes;
    // any other call could mutate the config out of the scan's sight and is
    // refused.
    const METHOD_FIELDS: &[(&str, &[&str])] = &[(
        "record_repository_crates",
        &["repository_crates", "repository_workspaces"],
    )];
    let mut mutated: Vec<String> = Vec::new();
    let overlay_code = scannable_code(&overlay);
    for (index, _) in overlay_code.match_indices("config.") {
        let rest = &overlay_code[index + "config.".len()..];
        let field: String = rest
            .chars()
            .take_while(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '_')
            .collect();
        let fields: Vec<String> = if rest[field.len()..].starts_with('(') {
            let Some((_, written)) = METHOD_FIELDS.iter().find(|(m, _)| *m == field) else {
                panic!(
                    "`apply_workspace_overlay` calls `config.{field}(`, which the scan \
                     cannot read; name the fields it writes in METHOD_FIELDS"
                );
            };
            written.iter().map(|w| w.to_string()).collect()
        } else {
            vec![field]
        };
        for field in fields {
            if !field.is_empty() && !mutated.contains(&field) {
                mutated.push(field);
            }
        }
    }
    assert_eq!(
        mutated.len(),
        12,
        "the overlay touches a different set of fields than the scan expects: \
         {mutated:?}"
    );
    if let Err(line) = every_config_use_names_a_field(&overlay) {
        panic!(
            "`apply_workspace_overlay` hands the config somewhere this scan \
             cannot read — spell every mutation `config.<field>`: {line}"
        );
    }
    for field in &mutated {
        assert!(
            restore.contains(&format!("config.{field} =")),
            "`apply_workspace_overlay` mutates `config.{field}` but \
             `OverlayFields::restore_into` does not restore it, so the value \
             leaks into the next per-crate iteration"
        );
    }
}

/// The release owner recorded by one iteration's overlay is rewound with the
/// other overlay fields, and every iteration records the repository's owner
/// from the full universe whichever workspace it overlays.
#[test]
fn every_iteration_reads_the_repository_owner_from_the_full_universe() {
    use anodizer_core::config::{CrateConfig, ReleaseConfig, WorkspaceConfig};
    let krate = |name: &str| CrateConfig {
        name: name.to_string(),
        path: ".".to_string(),
        release: Some(ReleaseConfig::default()),
        ..Default::default()
    };
    let ws = |name: &str| WorkspaceConfig {
        name: name.to_string(),
        crates: vec![krate(name)],
        ..Default::default()
    };
    let mut config = Config {
        project_name: "app".to_string(),
        workspaces: Some(vec![ws("app"), ws("op")]),
        ..Default::default()
    };
    let baseline = per_crate::OverlayFields::capture(&config);
    for name in ["op", "app", "op"] {
        baseline.restore_into(&mut config);
        assert!(config.repository_crates.is_none(), "rewound before {name}");
        assert!(
            config.repository_workspaces.is_none(),
            "rewound before {name}"
        );
        let workspace = ws(name);
        crate::commands::helpers::apply_workspace_overlay(&mut config, &workspace);
        assert_eq!(config.crates[0].name, name);
        assert_eq!(config.release_owner_crate_name(), "app", "overlay {name}");
        assert_eq!(
            config.runs_repository_level_artifacts(&[name.to_string()]),
            name == "app",
            "overlay {name}"
        );
    }
}

/// The signatures and certificates a harness signed with its ephemeral keys
/// (a blank production key leaves Sign in the harness) are taken out of the
/// registry and off the disk before the publish signs again; every other
/// artifact stays.
#[test]
fn ephemeral_signatures_are_stripped_before_the_publish_signs() {
    use anodizer_core::artifact::{Artifact, ArtifactKind};
    use anodizer_core::context::ContextOptions;
    let tmp = tempfile::tempdir().unwrap();
    let mut ctx = Context::new(Config::default(), ContextOptions::default());
    let seeds = [
        (ArtifactKind::Archive, "widget.tar.gz"),
        (ArtifactKind::Signature, "widget.tar.gz.sig"),
        (ArtifactKind::Certificate, "widget.tar.gz.pem"),
    ];
    for (kind, name) in seeds {
        let path = tmp.path().join(name);
        std::fs::write(&path, name).unwrap();
        ctx.artifacts.add(Artifact {
            kind,
            name: name.to_string(),
            path,
            target: None,
            crate_name: String::new(),
            metadata: Default::default(),
            size: None,
        });
    }
    let log = StageLogger::new("test", anodizer_core::log::Verbosity::Quiet);
    super::per_crate::strip_ephemeral_signatures(&mut ctx, &log);
    let left: Vec<&str> = ctx
        .artifacts
        .all()
        .iter()
        .map(|a| a.name.as_str())
        .collect();
    assert_eq!(left, vec!["widget.tar.gz"]);
    assert!(tmp.path().join("widget.tar.gz").exists());
    assert!(!tmp.path().join("widget.tar.gz.sig").exists());
    assert!(!tmp.path().join("widget.tar.gz.pem").exists());
}

/// A workspace's own `before:` block names its hooks under the workspace's
/// path, and the next pass's overlay of a workspace without one reads the
/// top-level path again.
#[test]
fn a_workspace_hook_block_is_named_under_its_workspace_and_rewound_per_pass() {
    use anodizer_core::config::{HooksConfig, WorkspaceConfig};
    let ws = |name: &str, before: Option<HooksConfig>| WorkspaceConfig {
        name: name.to_string(),
        before,
        ..Default::default()
    };
    let mut config = Config {
        project_name: "app".to_string(),
        workspaces: Some(vec![
            ws("app", None),
            ws("op", Some(HooksConfig::default())),
        ]),
        ..Default::default()
    };
    let baseline = per_crate::OverlayFields::capture(&config);
    let workspaces = config.workspaces.clone().unwrap();

    crate::commands::helpers::apply_workspace_overlay(&mut config, &workspaces[1]);
    assert_eq!(
        config.hook_list_key("before.hooks").timeout_key(0),
        "workspaces[1].before.hooks[0].timeout"
    );

    baseline.restore_into(&mut config);
    crate::commands::helpers::apply_workspace_overlay(&mut config, &workspaces[0]);
    assert_eq!(
        config.hook_list_key("before.hooks").timeout_key(0),
        "before.hooks[0].timeout"
    );
}

/// A flat dist fires the `after:` lane of the crates whose artifacts it
/// carries, so a dist built for one crate of three runs that crate's hook
/// alone.
#[test]
fn a_flat_dist_fires_only_the_crates_it_carries() {
    use anodizer_core::artifact::{Artifact, ArtifactKind};
    let config = Config {
        crates: ["a", "b", "c"]
            .into_iter()
            .map(|n| crate_with_lifecycle(n, None, None))
            .collect(),
        ..Default::default()
    };
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: "a.tar.gz".to_string(),
        path: std::path::PathBuf::from("a.tar.gz"),
        target: None,
        crate_name: "a".to_string(),
        metadata: Default::default(),
        size: None,
    });
    assert_eq!(super::crates_the_dist_carries(&ctx), ["a"]);
}

/// A top-level crate that shares a name with a workspace member shadows it,
/// so the per-crate publish loop applies no workspace overlay for it, as
/// every other mode does.
#[test]
fn a_top_level_crate_shadows_the_workspace_member_of_the_same_name() {
    use anodizer_core::config::WorkspaceConfig;
    let config = Config {
        crates: vec![crate_with_lifecycle("b", None, None)],
        workspaces: Some(vec![WorkspaceConfig {
            name: "ws".to_string(),
            crates: vec![
                crate_with_lifecycle("b", None, None),
                crate_with_lifecycle("c", None, None),
            ],
            ..Default::default()
        }]),
        ..Default::default()
    };
    assert!(config.workspace_declaring("b").is_none());
    assert_eq!(
        config.workspace_declaring("c").map(|w| w.name.as_str()),
        Some("ws")
    );
}

// hash_verify_preserved_dist over a dist an earlier publish run wrote to

use anodizer_core::test_helpers::package_signing::package_fixture;

fn prefixed_sha256(dir: &std::path::Path, bytes: &[u8]) -> String {
    let path = dir.join("digest-input");
    std::fs::write(&path, bytes).unwrap();
    let hex = anodizer_core::hashing::sha256_file(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    format!("sha256:{hex}")
}

/// `sha256:<hex>` of the deb `bytes` without its embedded signature.
fn unsigned_deb_sha256(bytes: &[u8]) -> String {
    use anodizer_core::package_signature::{PackageFormat, unsigned_sha256};
    format!(
        "sha256:{}",
        unsigned_sha256(PackageFormat::Deb, bytes).unwrap()
    )
}

/// The registry's packages for [`rewritten_dist`]: `linux/app.deb`, a deb.
fn deb_packages()
-> std::collections::BTreeMap<String, anodizer_core::package_signature::PackageFormat> {
    std::collections::BTreeMap::from([(
        "linux/app.deb".to_string(),
        anodizer_core::package_signature::PackageFormat::Deb,
    )])
}

/// Write the record of embedded signatures of `dist` with one entry.
fn write_record(dist: &std::path::Path, path: &str, format: &str, preserved: &str, unsigned: &str) {
    std::fs::write(
        dist.join(anodizer_core::dist::EMBEDDED_SIGNATURES_JSON),
        serde_json::json!({
            "version": 1,
            "packages": [{
                "path": path,
                "format": format,
                "preserved_sha256": preserved,
                "unsigned_sha256": unsigned,
                "action": "resigned",
                "key": "F4E532E63F185460",
            }],
        })
        .to_string(),
    )
    .unwrap();
}

/// A dist preserved with `signed.deb` and a checksum file, whose package an
/// earlier publish run replaced with `on_disk` and recorded. The context
/// holds the package's signature-free digest, as the harness writes it.
/// Returns the dist, its context and the set naming the checksum file as
/// regenerated.
fn rewritten_dist(
    on_disk: &[u8],
    record: bool,
) -> (
    tempfile::TempDir,
    PreservedDistContext,
    std::collections::BTreeSet<String>,
) {
    let tmp = tempfile::tempdir().unwrap();
    let preserved = package_fixture("signed.deb");
    let preserved_sha = prefixed_sha256(tmp.path(), &preserved);
    std::fs::create_dir(tmp.path().join("linux")).unwrap();
    std::fs::write(tmp.path().join("linux/app.deb"), on_disk).unwrap();
    std::fs::write(
        tmp.path().join("checksums.txt"),
        b"written by the earlier run",
    )
    .unwrap();
    let ctx = PreservedDistContext {
        artifacts: vec![
            PreservedArtifact {
                name: "app.deb".into(),
                path: "linux/app.deb".into(),
                sha256: preserved_sha.clone(),
                size: preserved.len() as u64,
                unsigned_sha256: Some(unsigned_deb_sha256(&preserved)),
            },
            PreservedArtifact {
                name: "checksums.txt".into(),
                path: "checksums.txt".into(),
                sha256: prefixed_sha256(tmp.path(), b"written by the determinism build"),
                size: 32,
                unsigned_sha256: None,
            },
        ],
        ..PreservedDistContext::default()
    };
    if record {
        write_record(
            tmp.path(),
            "linux/app.deb",
            "deb",
            &preserved_sha,
            &unsigned_deb_sha256(&preserved),
        );
    }
    let regenerated = std::collections::BTreeSet::from(["checksums.txt".to_string()]);
    (tmp, ctx, regenerated)
}

/// `signed2.deb` with a byte of its control archive changed, and a record
/// written to match it: the preserved digest copied from the context and
/// the signature-free digest taken from the changed file.
fn forged_dist() -> (
    tempfile::TempDir,
    PreservedDistContext,
    std::collections::BTreeSet<String>,
) {
    let mut altered = package_fixture("signed2.deb");
    // A byte of the control archive, the first member after `debian-binary`.
    altered[140] ^= 0x01;
    let (tmp, ctx, regenerated) = rewritten_dist(&altered, false);
    write_record(
        tmp.path(),
        "linux/app.deb",
        "deb",
        &ctx.artifacts[0].sha256,
        &unsigned_deb_sha256(&altered),
    );
    (tmp, ctx, regenerated)
}

/// A second publish run over a dist finds each package with another
/// signature than the preserved one and the checksum file written from the
/// new digests; the record of the first run accounts for both.
#[test]
fn hash_verify_accepts_a_package_an_earlier_publish_run_signed_again() {
    let (tmp, ctx, regenerated) = rewritten_dist(&package_fixture("signed2.deb"), true);
    hash_verify_preserved_dist(
        &ctx,
        tmp.path(),
        &regenerated,
        &Default::default(),
        &deb_packages(),
    )
    .unwrap();
    // The signature taken out is the same package too.
    std::fs::write(
        tmp.path().join("linux/app.deb"),
        package_fixture("unsigned.deb"),
    )
    .unwrap();
    hash_verify_preserved_dist(
        &ctx,
        tmp.path(),
        &regenerated,
        &Default::default(),
        &deb_packages(),
    )
    .unwrap();
}

/// Without the record, a package whose signature differs is a modified dist.
#[test]
fn hash_verify_rejects_a_package_with_another_signature_and_no_record() {
    let (tmp, ctx, regenerated) = rewritten_dist(&package_fixture("signed2.deb"), false);
    // The checksum file as preserved, so the package alone differs.
    std::fs::write(
        tmp.path().join("checksums.txt"),
        b"written by the determinism build",
    )
    .unwrap();
    let msg = format!(
        "{:#}",
        hash_verify_preserved_dist(
            &ctx,
            tmp.path(),
            &regenerated,
            &Default::default(),
            &deb_packages()
        )
        .unwrap_err()
    );
    assert!(msg.contains("bytes on disk diverge"), "{msg}");
    assert!(msg.contains("app.deb"), "{msg}");
}

/// A recorded package whose content apart from the signature changed after
/// the earlier run is refused.
#[test]
fn hash_verify_rejects_a_recorded_package_altered_after_the_earlier_run() {
    let mut altered = package_fixture("signed2.deb");
    // A byte of the control archive, the first member after `debian-binary`.
    altered[140] ^= 0x01;
    let (tmp, ctx, regenerated) = rewritten_dist(&altered, true);
    // The checksum file as preserved, so the package alone differs.
    std::fs::write(
        tmp.path().join("checksums.txt"),
        b"written by the determinism build",
    )
    .unwrap();
    let msg = format!(
        "{:#}",
        hash_verify_preserved_dist(
            &ctx,
            tmp.path(),
            &regenerated,
            &Default::default(),
            &deb_packages()
        )
        .unwrap_err()
    );
    assert!(
        msg.contains("app.deb") && msg.contains("refusing to ship"),
        "{msg}"
    );
    assert!(!msg.contains("checksums.txt"), "{msg}");
}

/// The record's preserved digest has to be one a context manifest holds: a
/// record written for another dist accounts for nothing here.
#[test]
fn hash_verify_rejects_a_record_whose_preserved_digest_no_context_holds() {
    let (tmp, mut ctx, regenerated) = rewritten_dist(&package_fixture("signed2.deb"), true);
    ctx.artifacts[0].sha256 = format!("sha256:{HELLO_WORLD_SHA256}");
    let msg = format!(
        "{:#}",
        hash_verify_preserved_dist(
            &ctx,
            tmp.path(),
            &regenerated,
            &Default::default(),
            &deb_packages()
        )
        .unwrap_err()
    );
    assert!(msg.contains("which no context manifest holds"), "{msg}");
}

/// A checksum file that differs from the preserved one passes only when
/// this run writes it again and an earlier run recorded a package: on a
/// dist no publish run wrote to, or under `--skip=checksum`, it is compared.
#[test]
fn hash_verify_compares_a_regenerated_file_unless_a_recorded_run_rewrote_it() {
    let (tmp, ctx, _) = rewritten_dist(&package_fixture("signed2.deb"), true);
    let msg = format!(
        "{:#}",
        hash_verify_preserved_dist(
            &ctx,
            tmp.path(),
            &Default::default(),
            &Default::default(),
            &deb_packages(),
        )
        .unwrap_err()
    );
    assert!(msg.contains("checksums.txt"), "{msg}");

    let (tmp, ctx, regenerated) = rewritten_dist(&package_fixture("signed.deb"), false);
    let msg = format!(
        "{:#}",
        hash_verify_preserved_dist(
            &ctx,
            tmp.path(),
            &regenerated,
            &Default::default(),
            &deb_packages()
        )
        .unwrap_err()
    );
    assert!(msg.contains("checksums.txt"), "{msg}");
}

/// A record written to match a changed package vouches for nothing: the
/// signature-free digest is compared with the one `context.json` holds.
#[test]
fn hash_verify_rejects_a_changed_package_whose_record_was_rewritten_to_match() {
    let (tmp, ctx, regenerated) = forged_dist();
    let msg = format!(
        "{:#}",
        hash_verify_preserved_dist(
            &ctx,
            tmp.path(),
            &regenerated,
            &Default::default(),
            &deb_packages()
        )
        .unwrap_err()
    );
    assert!(
        msg.contains("app.deb")
            && msg.contains("is no longer the preserved package's")
            && msg.contains(&format!(
                "context manifest: [{}]",
                ctx.artifacts[0].unsigned_sha256.as_deref().unwrap()
            ))
            && msg.contains("modified after the determinism check"),
        "{msg}"
    );
}

/// A dist preserved by a release that wrote no signature-free digest into
/// `context.json` is checked against the record's own value: a package
/// signed again passes, a recorded package changed afterwards is refused,
/// and a record rewritten together with the package passes, which only the
/// context's own digest can catch.
#[test]
fn hash_verify_falls_back_to_the_records_digest_for_a_context_without_one() {
    let (tmp, mut ctx, regenerated) = rewritten_dist(&package_fixture("signed2.deb"), true);
    ctx.artifacts[0].unsigned_sha256 = None;
    hash_verify_preserved_dist(
        &ctx,
        tmp.path(),
        &regenerated,
        &Default::default(),
        &deb_packages(),
    )
    .unwrap();

    let mut altered = package_fixture("signed2.deb");
    altered[140] ^= 0x01;
    std::fs::write(tmp.path().join("linux/app.deb"), &altered).unwrap();
    let msg = format!(
        "{:#}",
        hash_verify_preserved_dist(
            &ctx,
            tmp.path(),
            &regenerated,
            &Default::default(),
            &deb_packages()
        )
        .unwrap_err()
    );
    assert!(msg.contains("modified after that run"), "{msg}");

    let (tmp, mut ctx, regenerated) = forged_dist();
    ctx.artifacts[0].unsigned_sha256 = None;
    hash_verify_preserved_dist(
        &ctx,
        tmp.path(),
        &regenerated,
        &Default::default(),
        &deb_packages(),
    )
    .unwrap();
}

/// The record exempts only a file the artifact registry names as a deb, rpm,
/// apk or source rpm: an `ar` archive that reads as a deb, listed in the
/// record as one, is compared like any file and refused.
#[test]
fn hash_verify_rejects_a_record_naming_a_file_that_is_no_package() {
    for with_context_digest in [true, false] {
        let (tmp, mut ctx, regenerated) = rewritten_dist(&package_fixture("signed2.deb"), true);
        if !with_context_digest {
            ctx.artifacts[0].unsigned_sha256 = None;
        }
        // An empty package map: the registry names the file as no package.
        let msg = format!(
            "{:#}",
            hash_verify_preserved_dist(
                &ctx,
                tmp.path(),
                &regenerated,
                &Default::default(),
                &Default::default()
            )
            .unwrap_err()
        );
        assert!(
            msg.contains("app.deb")
                && msg.contains("does not name as a deb, rpm, apk or source rpm"),
            "{msg}"
        );
    }
}

/// The package's format is the registry's: a record naming another one is
/// refused before the file is read as that format.
#[test]
fn hash_verify_rejects_a_record_naming_another_format_than_the_registry() {
    use anodizer_core::package_signature::PackageFormat;
    let (tmp, ctx, regenerated) = rewritten_dist(&package_fixture("signed2.deb"), false);
    write_record(
        tmp.path(),
        "linux/app.deb",
        "rpm",
        &ctx.artifacts[0].sha256,
        ctx.artifacts[0].unsigned_sha256.as_deref().unwrap(),
    );
    let msg = format!(
        "{:#}",
        hash_verify_preserved_dist(
            &ctx,
            tmp.path(),
            &regenerated,
            &Default::default(),
            &deb_packages()
        )
        .unwrap_err()
    );
    assert!(
        msg.contains("with the format 'rpm'") && msg.contains("names it as deb"),
        "{msg}"
    );

    // The registry's format decides the other way round too.
    write_record(
        tmp.path(),
        "linux/app.deb",
        "deb",
        &ctx.artifacts[0].sha256,
        ctx.artifacts[0].unsigned_sha256.as_deref().unwrap(),
    );
    let as_rpm =
        std::collections::BTreeMap::from([("linux/app.deb".to_string(), PackageFormat::Rpm)]);
    let msg = format!(
        "{:#}",
        hash_verify_preserved_dist(&ctx, tmp.path(), &regenerated, &Default::default(), &as_rpm)
            .unwrap_err()
    );
    assert!(msg.contains("names it as rpm"), "{msg}");
}

/// A registry of crate `app` holding a checksum file, the two attestation
/// outputs and a package under `dist`, with attestations on.
fn regenerated_ctx(dist: &std::path::Path, skip: &[&str]) -> Context {
    use anodizer_core::artifact::{Artifact, ArtifactKind};
    let mut ctx = anodizer_core::test_helpers::TestContextBuilder::new()
        .skip_stages(skip.iter().map(|s| s.to_string()).collect())
        .crates(vec![anodizer_core::config::CrateConfig {
            name: "app".to_string(),
            ..Default::default()
        }])
        .build();
    ctx.config.attestations = Some(anodizer_core::config::AttestationConfig {
        enabled: true,
        ..Default::default()
    });
    for (kind, name, meta) in [
        (ArtifactKind::Checksum, "checksums.txt", None),
        (
            ArtifactKind::Metadata,
            "subjects.json",
            Some("attestation_subjects"),
        ),
        (
            ArtifactKind::UploadableFile,
            "attest/app.intoto.jsonl",
            Some("attestation_statement"),
        ),
        (ArtifactKind::LinuxPackage, "linux/app.deb", None),
    ] {
        ctx.artifacts.add(Artifact {
            kind,
            name: name.to_string(),
            path: dist.join(name),
            target: None,
            crate_name: "app".to_string(),
            metadata: meta
                .map(|k| (k.to_string(), "true".to_string()))
                .into_iter()
                .collect(),
            size: None,
        });
    }
    ctx
}

/// The files this run's stages write again are the checksum files and the
/// attestation outputs, each only while its stage runs: a stage in `--skip`
/// and a stage its config turns off both leave their files to the hash
/// check.
#[test]
fn regenerated_paths_names_the_checksum_and_attestation_files_their_stages_write() {
    use anodizer_core::config::{ChecksumConfig, Defaults, StringOrBool};
    let dist = std::path::PathBuf::from("dist/app");
    let listed = |ctx: &mut Context| {
        super::per_crate::regenerated_paths(ctx, &dist)
            .unwrap()
            .into_iter()
            .collect::<Vec<_>>()
    };
    let all = ["attest/app.intoto.jsonl", "checksums.txt", "subjects.json"];
    let attestations = ["attest/app.intoto.jsonl", "subjects.json"];
    assert_eq!(listed(&mut regenerated_ctx(&dist, &[])), all);
    assert_eq!(
        listed(&mut regenerated_ctx(&dist, &["checksum"])),
        attestations
    );
    assert_eq!(
        listed(&mut regenerated_ctx(&dist, &["attest"])),
        ["checksums.txt"]
    );

    let mut ctx = regenerated_ctx(&dist, &[]);
    ctx.config.defaults = Some(Defaults {
        checksum: Some(ChecksumConfig {
            skip: Some(StringOrBool::Bool(true)),
            ..Default::default()
        }),
        ..Default::default()
    });
    assert_eq!(listed(&mut ctx), attestations);

    let mut ctx = regenerated_ctx(&dist, &[]);
    ctx.config.attestations.as_mut().unwrap().skip = Some(StringOrBool::Bool(true));
    assert_eq!(listed(&mut ctx), ["checksums.txt"]);

    let mut ctx = regenerated_ctx(&dist, &[]);
    ctx.config.attestations.as_mut().unwrap().enabled = false;
    assert_eq!(listed(&mut ctx), ["checksums.txt"]);

    let mut ctx = regenerated_ctx(&dist, &[]);
    ctx.config.attestations = None;
    assert_eq!(listed(&mut ctx), ["checksums.txt"]);
}

/// On a second run over a dist whose packages the first run signed again, a
/// checksum file the config now keeps the stage from writing is compared
/// with the preserved one, so an edited copy is refused.
#[test]
fn hash_verify_compares_a_stale_file_its_stage_is_configured_not_to_write() {
    use anodizer_core::config::{ChecksumConfig, Defaults, StringOrBool};
    let (tmp, preserved, _) = rewritten_dist(&package_fixture("signed2.deb"), true);
    let verify = |ctx: &mut Context| {
        let regenerated = super::per_crate::regenerated_paths(ctx, tmp.path()).unwrap();
        hash_verify_preserved_dist(
            &preserved,
            tmp.path(),
            &regenerated,
            &Default::default(),
            &deb_packages(),
        )
    };
    verify(&mut regenerated_ctx(tmp.path(), &[])).unwrap();

    let mut ctx = regenerated_ctx(tmp.path(), &[]);
    ctx.config.defaults = Some(Defaults {
        checksum: Some(ChecksumConfig {
            skip: Some(StringOrBool::Bool(true)),
            ..Default::default()
        }),
        ..Default::default()
    });
    let msg = format!("{:#}", verify(&mut ctx).unwrap_err());
    assert!(
        msg.contains("checksums.txt") && msg.contains("bytes on disk diverge"),
        "{msg}"
    );
}

/// The attestation outputs the attest stage of this run writes again or
/// removes are left out of the comparison with no record, whether an
/// earlier run narrowed the file or removed it; a stage that is skipped or
/// turned off for the crate leaves them compared, and so is a missing file
/// under any other name.
#[test]
fn hash_verify_passes_over_an_attestation_output_the_attest_stage_handles_again() {
    use anodizer_core::config::StringOrBool;
    let tmp = tempfile::tempdir().unwrap();
    let dist = tmp.path();
    let entry = |path: &str| PreservedArtifact {
        name: path.into(),
        path: path.into(),
        sha256: prefixed_sha256(dist, b"written by the determinism build"),
        size: 32,
        unsigned_sha256: None,
    };
    // `subjects.json` is the registry's own entry, narrowed by an earlier
    // run; the two named files were removed by one, registry entry included.
    std::fs::write(dist.join("subjects.json"), b"narrowed by an earlier run").unwrap();
    let preserved = PreservedDistContext {
        artifacts: vec![
            entry("subjects.json"),
            entry("attestation-subjects.json"),
            entry("app.attestation.intoto.jsonl"),
        ],
        ..PreservedDistContext::default()
    };
    let verify = |ctx: &mut Context, preserved: &PreservedDistContext| {
        let attestations =
            super::per_crate::rewritten_attestation_paths(ctx, dist, preserved).unwrap();
        hash_verify_preserved_dist(
            preserved,
            dist,
            &Default::default(),
            &attestations,
            &Default::default(),
        )
        .map_err(|e| format!("{e:#}"))
    };
    verify(&mut regenerated_ctx(dist, &[]), &preserved).unwrap();

    let msg = verify(&mut regenerated_ctx(dist, &["attest"]), &preserved).unwrap_err();
    assert!(msg.contains("app.attestation.intoto.jsonl"), "{msg}");
    let mut off = regenerated_ctx(dist, &[]);
    off.config.attestations.as_mut().unwrap().skip = Some(StringOrBool::Bool(true));
    let msg = verify(&mut off, &preserved).unwrap_err();
    assert!(msg.contains("app.attestation.intoto.jsonl"), "{msg}");

    // A missing file the stage does not write stays an error, at the dist
    // root and below it.
    for other in ["checksums.txt", "linux/attestation-subjects.json"] {
        let mut preserved = preserved.clone();
        preserved.artifacts.push(entry(other));
        let msg = verify(&mut regenerated_ctx(dist, &[]), &preserved).unwrap_err();
        assert!(
            msg.contains("hashing preserved artifact") && msg.contains(other),
            "{msg}"
        );
    }

    // `--crate a` over a dist holding two crates' subjects, both changed
    // since the build: the stage writes a's again and reads nothing of b's,
    // so b's is compared and a's is passed over.
    use anodizer_core::artifact::{Artifact, ArtifactKind};
    let two = tempfile::tempdir().unwrap();
    let dist = two.path();
    let built = b"written by the determinism build";
    let subjects = |name: &str| format!("{name}.attestation-subjects.json");
    let two_crates = |selected: &[&str]| {
        let mut ctx = anodizer_core::test_helpers::TestContextBuilder::new()
            .crates(
                ["a", "b"]
                    .iter()
                    .map(|name| anodizer_core::config::CrateConfig {
                        name: name.to_string(),
                        ..Default::default()
                    })
                    .collect(),
            )
            .selected_crates(selected.iter().map(|s| s.to_string()).collect())
            .build();
        ctx.config.attestations = Some(anodizer_core::config::AttestationConfig {
            enabled: true,
            ..Default::default()
        });
        for name in ["a", "b"] {
            ctx.artifacts.add(Artifact {
                kind: ArtifactKind::Metadata,
                name: subjects(name),
                path: dist.join(subjects(name)),
                target: None,
                crate_name: name.to_string(),
                metadata: [("attestation_subjects".to_string(), "true".to_string())].into(),
                size: None,
            });
        }
        ctx
    };
    let listed = |path: String| PreservedArtifact {
        name: path.clone(),
        path,
        sha256: prefixed_sha256(dist, built),
        size: 32,
        unsigned_sha256: None,
    };
    let mut preserved = PreservedDistContext {
        artifacts: vec![listed(subjects("a")), listed(subjects("b"))],
        ..PreservedDistContext::default()
    };
    let verify = |ctx: &mut Context, preserved: &PreservedDistContext| {
        let attestations =
            super::per_crate::rewritten_attestation_paths(ctx, dist, preserved).unwrap();
        hash_verify_preserved_dist(
            preserved,
            dist,
            &Default::default(),
            &attestations,
            &Default::default(),
        )
        .map_err(|e| format!("{e:#}"))
    };
    for name in ["a", "b"] {
        std::fs::write(dist.join(subjects(name)), b"changed after the build").unwrap();
    }
    verify(&mut two_crates(&[]), &preserved).unwrap();
    verify(&mut two_crates(&["b"]), &preserved).unwrap_err();
    let msg = verify(&mut two_crates(&["a"]), &preserved).unwrap_err();
    assert!(
        msg.contains(&subjects("b"))
            && msg.contains("bytes on disk diverge")
            && !msg.contains(&subjects("a")),
        "{msg}"
    );
    std::fs::write(dist.join(subjects("b")), built).unwrap();
    verify(&mut two_crates(&["a"]), &preserved).unwrap();

    // A file an earlier run removed, registry entry included, is passed
    // over only for a crate the run selects.
    preserved
        .artifacts
        .push(listed("b.attestation.intoto.jsonl".to_string()));
    verify(&mut two_crates(&["b"]), &preserved).unwrap_err();
    let msg = verify(&mut two_crates(&["a"]), &preserved).unwrap_err();
    assert!(
        msg.contains("hashing preserved artifact") && msg.contains("b.attestation.intoto.jsonl"),
        "{msg}"
    );
    std::fs::write(dist.join(subjects("a")), built).unwrap();
    verify(&mut two_crates(&["b"]), &preserved).unwrap();
}

// hash_verify_preserved_dist over attestation outputs an earlier leg rewrote

/// A dist whose `context.json` lists the subjects of crates `a` and `b` as
/// the build wrote them, read by a run whose attest stage handles neither
/// (the empty `attestations` set: `--crate` left both out).
struct RecordedOutputs {
    tmp: tempfile::TempDir,
    preserved: PreservedDistContext,
}

impl RecordedOutputs {
    const BUILT: &'static [u8] = b"written by the determinism build";
    const A: &'static str = "a.attestation-subjects.json";
    const B: &'static str = "b.attestation-subjects.json";

    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let sha256 = prefixed_sha256(tmp.path(), Self::BUILT);
        let preserved = PreservedDistContext {
            artifacts: [Self::A, Self::B]
                .iter()
                .map(|path| PreservedArtifact {
                    name: path.to_string(),
                    path: path.to_string(),
                    sha256: sha256.clone(),
                    size: Self::BUILT.len() as u64,
                    unsigned_sha256: None,
                })
                .collect(),
            ..PreservedDistContext::default()
        };
        Self { tmp, preserved }
    }

    fn dist(&self) -> &std::path::Path {
        self.tmp.path()
    }

    /// Leave `bytes` at `name`, or no file for `None`.
    fn on_disk(&self, name: &str, bytes: Option<&[u8]>) {
        let path = self.dist().join(name);
        match bytes {
            Some(bytes) => std::fs::write(path, bytes).unwrap(),
            None => drop(std::fs::remove_file(path)),
        }
    }

    /// Write the record an earlier publish run left: each output with the
    /// bytes it wrote, or `None` for one it removed.
    fn record(&self, outputs: &[(&str, Option<&[u8]>)]) {
        let record = anodizer_stage_attest::AttestationOutputRecord {
            version: 1,
            outputs: outputs
                .iter()
                .map(|(path, bytes)| anodizer_stage_attest::RecordedOutput {
                    path: path.to_string(),
                    sha256: bytes.map(|bytes| prefixed_sha256(self.dist(), bytes)),
                })
                .collect(),
        };
        std::fs::write(
            anodizer_stage_attest::AttestationOutputRecord::path(self.dist()),
            serde_json::to_string_pretty(&record).unwrap(),
        )
        .unwrap();
    }

    fn verify(&self) -> std::result::Result<(), String> {
        hash_verify_preserved_dist(
            &self.preserved,
            self.dist(),
            &Default::default(),
            &Default::default(),
            &Default::default(),
        )
        .map_err(|e| format!("{e:#}"))
    }
}

/// An output the run's attest stage leaves alone passes in exactly the state
/// an earlier publish run recorded: narrowed to the recorded bytes, or
/// absent when recorded as removed.
#[test]
fn hash_verify_accepts_an_unselected_crates_attestation_output_in_the_state_an_earlier_run_recorded()
 {
    let dist = RecordedOutputs::new();
    let narrowed: &[u8] = b"narrowed by the leg that uploads no package";
    dist.on_disk(RecordedOutputs::A, Some(narrowed));
    dist.on_disk(RecordedOutputs::B, None);
    dist.record(&[
        (RecordedOutputs::A, Some(narrowed)),
        (RecordedOutputs::B, None),
    ]);
    dist.verify().unwrap();

    // The record file itself is never compared, even when a context lists it.
    let mut listing_the_record = RecordedOutputs::new();
    for name in [RecordedOutputs::A, RecordedOutputs::B] {
        listing_the_record.on_disk(name, Some(RecordedOutputs::BUILT));
    }
    listing_the_record.record(&[]);
    listing_the_record
        .preserved
        .artifacts
        .push(PreservedArtifact {
            name: anodizer_core::dist::ATTESTATION_OUTPUTS_JSON.into(),
            path: anodizer_core::dist::ATTESTATION_OUTPUTS_JSON.into(),
            sha256: "sha256:00".into(),
            size: 2,
            unsigned_sha256: None,
        });
    listing_the_record.verify().unwrap();
}

/// A recorded output whose bytes are no longer the recorded ones is refused,
/// naming the file and the record; so is one the record lists as written
/// that is gone.
#[test]
fn hash_verify_refuses_a_recorded_attestation_output_changed_after_the_record() {
    let dist = RecordedOutputs::new();
    dist.on_disk(RecordedOutputs::B, Some(RecordedOutputs::BUILT));
    dist.on_disk(RecordedOutputs::A, Some(b"changed by hand"));
    dist.record(&[(RecordedOutputs::A, Some(b"narrowed"))]);
    let msg = dist.verify().unwrap_err();
    assert!(
        msg.contains(RecordedOutputs::A)
            && msg.contains("is neither the file the build wrote nor the state")
            && msg.contains("attestation-outputs.json records for it (recorded: sha256:")
            && msg.contains("refusing to ship"),
        "{msg}"
    );

    dist.on_disk(RecordedOutputs::A, None);
    let msg = dist.verify().unwrap_err();
    assert!(
        msg.contains(RecordedOutputs::A)
            && msg.contains(
                "is missing, and attestation-outputs.json records it as written by an earlier \
                 publish run over this dist"
            ),
        "{msg}"
    );

    // The bytes the build wrote pass whatever the record says.
    dist.on_disk(RecordedOutputs::A, Some(RecordedOutputs::BUILT));
    dist.verify().unwrap();
}

/// An output removed by hand, with no record or with a record that does not
/// list it, is refused as any missing preserved file is.
#[test]
fn hash_verify_refuses_an_attestation_output_removed_by_hand_with_no_record() {
    let dist = RecordedOutputs::new();
    dist.on_disk(RecordedOutputs::A, Some(RecordedOutputs::BUILT));
    dist.on_disk(RecordedOutputs::B, None);
    for record in [false, true] {
        if record {
            dist.record(&[(RecordedOutputs::A, Some(RecordedOutputs::BUILT))]);
        }
        let msg = dist.verify().unwrap_err();
        assert!(
            msg.contains("hashing preserved artifact") && msg.contains(RecordedOutputs::B),
            "record written: {record}: {msg}"
        );
    }
}

/// An output recorded as removed that is on disk again is refused unless
/// its bytes are the ones the build recorded in `context.json`.
#[test]
fn hash_verify_refuses_an_output_recorded_as_removed_that_is_present_unless_it_is_as_built() {
    let dist = RecordedOutputs::new();
    dist.on_disk(RecordedOutputs::A, Some(RecordedOutputs::BUILT));
    dist.record(&[(RecordedOutputs::B, None)]);
    dist.on_disk(RecordedOutputs::B, Some(b"put back by hand"));
    let msg = dist.verify().unwrap_err();
    assert!(
        msg.contains(RecordedOutputs::B)
            && msg.contains(
                "attestation-outputs.json records for it (recorded as removed, on disk: sha256:"
            ),
        "{msg}"
    );
    dist.on_disk(RecordedOutputs::B, Some(RecordedOutputs::BUILT));
    dist.verify().unwrap();
}

/// The record vouches only for a file at the dist root under a name the
/// attest stage writes: any other file it lists is compared with
/// `context.json` as if the record were not there.
#[test]
fn hash_verify_reads_the_attestation_record_for_no_file_the_attest_stage_does_not_write() {
    for other in ["checksums.txt", "linux/a.attestation-subjects.json"] {
        let mut dist = RecordedOutputs::new();
        for name in [RecordedOutputs::A, RecordedOutputs::B] {
            dist.on_disk(name, Some(RecordedOutputs::BUILT));
        }
        dist.preserved.artifacts.push(PreservedArtifact {
            name: other.into(),
            path: other.into(),
            sha256: prefixed_sha256(dist.dist(), RecordedOutputs::BUILT),
            size: RecordedOutputs::BUILT.len() as u64,
            unsigned_sha256: None,
        });
        std::fs::create_dir_all(dist.dist().join("linux")).unwrap();
        dist.on_disk(other, Some(b"changed"));
        dist.record(&[(other, Some(b"changed"))]);
        let msg = dist.verify().unwrap_err();
        assert!(
            msg.contains("bytes on disk diverge") && msg.contains(other),
            "{msg}"
        );
        dist.on_disk(other, None);
        dist.record(&[(other, None)]);
        let msg = dist.verify().unwrap_err();
        assert!(
            msg.contains("hashing preserved artifact") && msg.contains(other),
            "{msg}"
        );
    }
}
