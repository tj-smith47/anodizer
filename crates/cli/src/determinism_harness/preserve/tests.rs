use super::context::*;
use super::entries::*;
use super::*;
use anodizer_core::{ArtifactRow, DeterminismReport};
use tempfile::TempDir;

fn test_log() -> StageLogger {
    StageLogger::new("check-determinism", anodizer_core::log::Verbosity::Normal)
}

fn empty_report(commit: &str) -> DeterminismReport {
    DeterminismReport {
        schema_version: 1,
        anodizer_version: "test".into(),
        commit: commit.into(),
        commit_timestamp: 1_715_000_000,
        runs: 2,
        stages_under_test: vec![],
        allowlist: anodizer_core::AllowList::default(),
        artifacts: vec![],
        drift: vec![],
        drift_count: 0,
    }
}

/// Regression: `collect_preserved_entries` must look up report rows by
/// the same relative-path key that `hash_artifacts` uses as the map key
/// (dist-root-relative, forward-slash-normalized). A flat file
/// `foo.tar.gz` placed directly under `dest` has rel `"foo.tar.gz"`, so
/// `ArtifactRow.name` must also be `"foo.tar.gz"` (no `dist/` prefix —
/// that prefix is stripped by `hash_artifacts`). If the lookup misses,
/// context.json re-hashes from disk and this test's post-mutation
/// assertion fails.
#[test]
fn write_context_prefers_report_hash_over_fresh_rehash() {
    let tmp = TempDir::new().unwrap();
    let dest = tmp.path();
    std::fs::write(dest.join("foo.tar.gz"), b"original-bytes").unwrap();
    let recorded_hash = {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(b"original-bytes");
        format!(
            "sha256:{}",
            anodizer_core::hashing::hex_lower(&h.finalize())
        )
    };
    let mut report = empty_report("deadbeef");
    report.artifacts.push(ArtifactRow {
        // Name matches the dist-root-relative key `hash_artifacts`
        // would produce for `dist/foo.tar.gz` (i.e. "foo.tar.gz").
        name: "foo.tar.gz".into(),
        path: "dist/foo.tar.gz".into(),
        size_bytes: b"original-bytes".len() as u64,
        stage: "archive".into(),
        deterministic: true,
        nondeterministic_reason: None,
        hash: Some(recorded_hash.clone()),
        hashes: vec![],
    });

    // Mutate the preserved bytes AFTER the report was recorded.
    // If context.json re-hashes from disk, it'll record the
    // mutated hash and the assertion below will fail.
    std::fs::write(dest.join("foo.tar.gz"), b"mutated-bytes-after-record").unwrap();

    write_preserved_dist_context(
        dest,
        ContextInputs {
            report: &report,
            harness_targets: None,
            version_hint: "",
            selection: &[],
        },
        &test_log(),
    )
    .expect("write_preserved_dist_context");

    let ctx_bytes = std::fs::read(dest.join("context.json")).unwrap();
    let ctx: PreservedDistContext = serde_json::from_slice(&ctx_bytes).unwrap();
    // The preserved-dist contains foo.tar.gz; the manifest must
    // record the REPORT's hash (`recorded_hash`), not a fresh hash
    // of the mutated bytes.
    let entry = ctx
        .artifacts
        .iter()
        .find(|a| a.name == "foo.tar.gz")
        .expect("manifest must include foo.tar.gz");
    assert_eq!(
        entry.sha256, recorded_hash,
        "context.json must prefer the report's hash over re-hashing disk bytes"
    );
}

/// When artifacts.json carries no `target` entries (or is missing),
/// `targets` falls back to the harness's `--targets=<csv>` list so
/// the manifest's `targets` field is non-empty for production runs.
#[test]
fn targets_falls_back_to_harness_targets_when_artifacts_json_lacks_them() {
    let tmp = TempDir::new().unwrap();
    let dest = tmp.path();
    // No artifacts.json at all → fallback to harness_targets.
    let report = empty_report("c0ffee");
    let harness_targets = vec![
        "x86_64-unknown-linux-gnu".to_string(),
        "aarch64-unknown-linux-gnu".to_string(),
    ];
    write_preserved_dist_context(
        dest,
        ContextInputs {
            report: &report,
            harness_targets: Some(&harness_targets),
            version_hint: "0.0.0-fixture",
            selection: &[],
        },
        &test_log(),
    )
    .unwrap();
    let ctx: PreservedDistContext =
        serde_json::from_slice(&std::fs::read(dest.join("context.json")).unwrap()).unwrap();
    assert_eq!(
        ctx.targets,
        vec![
            "aarch64-unknown-linux-gnu".to_string(),
            "x86_64-unknown-linux-gnu".to_string()
        ],
        "harness_targets must populate `targets` when artifacts.json is missing"
    );
    assert_eq!(
        ctx.version, "0.0.0-fixture",
        "version_hint must populate `version` when metadata.json is missing"
    );
}

/// A malformed sibling JSON must not abort the manifest write —
/// the function warns and falls back to harness-supplied defaults
/// so a corrupted sibling can't take down the preserve.
#[test]
fn malformed_sibling_json_falls_back_to_defaults() {
    let tmp = TempDir::new().unwrap();
    let dest = tmp.path();
    std::fs::write(dest.join("artifacts.json"), b"{not valid json").unwrap();
    std::fs::write(dest.join("metadata.json"), b"also not valid").unwrap();
    let report = empty_report("badf00d");
    let harness_targets = vec!["x86_64-pc-windows-msvc".to_string()];
    // Must NOT error; must produce a context.json with the
    // harness-supplied fallbacks.
    write_preserved_dist_context(
        dest,
        ContextInputs {
            report: &report,
            harness_targets: Some(&harness_targets),
            version_hint: "1.2.3-snapshot",
            selection: &[],
        },
        &test_log(),
    )
    .expect("malformed sibling JSON must not abort the manifest write");
    let ctx: PreservedDistContext =
        serde_json::from_slice(&std::fs::read(dest.join("context.json")).unwrap()).unwrap();
    assert_eq!(ctx.targets, vec!["x86_64-pc-windows-msvc".to_string()]);
    assert_eq!(ctx.version, "1.2.3-snapshot");
}

/// The write must be atomic. After a successful call there is no
/// `context.json.tmp` sibling — the rename moved the staged file
/// into place, so a partial mid-write `.tmp` can't be mistaken
/// for the canonical manifest by a downstream reader.
#[test]
fn write_context_is_atomic_no_tmp_left_behind() {
    let tmp = TempDir::new().unwrap();
    let dest = tmp.path();
    let report = empty_report("a1b2c3d");
    write_preserved_dist_context(
        dest,
        ContextInputs {
            report: &report,
            harness_targets: None,
            version_hint: "",
            selection: &[],
        },
        &test_log(),
    )
    .unwrap();
    assert!(dest.join("context.json").exists());
    assert!(
        !dest.join("context.json.tmp").exists(),
        "atomic write must rename the .tmp away on success"
    );
}

/// Regression test: the preserved-dist manifest MUST NOT list
/// the sibling harness manifests (`artifacts.json`,
/// `metadata.json`) as preserved artifacts. The action's post-
/// harness rename step labels them per-shard so multi-shard
/// `download-artifact merge-multiple: true` does not collide;
/// recording them under the un-suffixed name leaves dangling
/// references that the publish-only hash-verify chokes on
/// (`hashing preserved artifact ./dist/artifacts.json: No such
/// file or directory`). They are pipeline metadata, not
/// shippable artifacts; publish-only discovers them directly via
/// `discover_artifacts_manifests`.
#[test]
fn context_excludes_harness_sidecar_manifests() {
    use anodizer_core::dist::{ARTIFACTS_JSON, CONTEXT_JSON, METADATA_JSON};
    let tmp = TempDir::new().unwrap();
    let dest = tmp.path();
    // Plant the three harness sidecars (named via the shared
    // `anodizer_core::dist` consts the writers emit) + their atomic
    // `.tmp` siblings + one real artifact. The test then asserts the
    // allow-list excludes exactly the const-named sidecars: if a
    // writer rename desynced from the allow-list, this guard fails.
    std::fs::write(dest.join(ARTIFACTS_JSON), b"[]").unwrap();
    std::fs::write(dest.join(METADATA_JSON), b"{}").unwrap();
    std::fs::write(dest.join(format!("{CONTEXT_JSON}.tmp")), b"half-written").unwrap();
    std::fs::write(dest.join(format!("{METADATA_JSON}.tmp")), b"half-written").unwrap();
    std::fs::write(dest.join("foo.tar.gz"), b"real artifact bytes").unwrap();
    let report = empty_report("c0ffee");
    write_preserved_dist_context(
        dest,
        ContextInputs {
            report: &report,
            harness_targets: None,
            version_hint: "0.0.0-fixture",
            selection: &[],
        },
        &test_log(),
    )
    .unwrap();
    let ctx: PreservedDistContext =
        serde_json::from_slice(&std::fs::read(dest.join(CONTEXT_JSON)).unwrap()).unwrap();
    let names: Vec<&str> = ctx.artifacts.iter().map(|a| a.name.as_str()).collect();
    let sidecars = [
        ARTIFACTS_JSON.to_string(),
        METADATA_JSON.to_string(),
        CONTEXT_JSON.to_string(),
        format!("{CONTEXT_JSON}.tmp"),
        format!("{METADATA_JSON}.tmp"),
    ];
    for sidecar in &sidecars {
        assert!(
            !names.contains(&sidecar.as_str()),
            "sidecar {sidecar:?} must not appear as a preserved artifact (would dangle after rename): {names:?}"
        );
    }
    assert!(
        names.contains(&"foo.tar.gz"),
        "real artifacts must still be preserved: {names:?}"
    );
}

/// Raw cargo binaries live outside `dist/` in the harness worktree
/// (under `.det-tmp/target/<triple>/release/`) and would be lost
/// when the worktree is dropped. `preserve_raw_binaries` mirrors
/// them into `<dest>/_preserved-bin/<triple>/<basename>` and rewrites
/// the manifest path so publish-only's `SignStage` resolves them
/// under the preserved tree.
#[test]
fn preserve_raw_binaries_copies_under_preserved_bin_subdir_and_rewrites_manifest() {
    let worktree = TempDir::new().unwrap();
    let dest = TempDir::new().unwrap();
    let triple = "x86_64-unknown-linux-gnu";
    let bin_rel = format!(".det-tmp/target/{triple}/release/cfgd");
    let bin_src = worktree.path().join(&bin_rel);
    std::fs::create_dir_all(bin_src.parent().unwrap()).unwrap();
    std::fs::write(&bin_src, b"raw-binary-bytes").unwrap();

    std::fs::write(
        dest.path().join("artifacts.json"),
        serde_json::to_string_pretty(&serde_json::json!([
            {
                "kind": "binary",
                "name": "cfgd",
                "path": bin_rel,
                "target": triple,
                "crate_name": "cfgd",
                "metadata": {}
            }
        ]))
        .unwrap(),
    )
    .unwrap();

    preserve_raw_binaries(worktree.path(), dest.path(), &test_log())
        .expect("preserve_raw_binaries must succeed");

    let copied = dest
        .path()
        .join(PRESERVED_BIN_SUBDIR)
        .join(triple)
        .join("cfgd");
    assert!(
        copied.is_file(),
        "raw binary must land at <dest>/{PRESERVED_BIN_SUBDIR}/<triple>/<name>; \
         got missing {}",
        copied.display()
    );
    assert_eq!(std::fs::read(&copied).unwrap(), b"raw-binary-bytes");

    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dest.path().join("artifacts.json")).unwrap())
            .unwrap();
    let entry = &manifest.as_array().unwrap()[0];
    assert_eq!(
        entry["path"].as_str().unwrap(),
        format!("dist/{PRESERVED_BIN_SUBDIR}/{triple}/cfgd"),
        "manifest path must be rewritten to dist/{PRESERVED_BIN_SUBDIR}/<triple>/<name> so \
         load_artifacts_from_manifest re-anchors onto the preserved tree"
    );
}

/// A non-Binary manifest entry next to a Binary entry must not be
/// rewritten — the path-rewrite is scoped to the curated raw-build-
/// output kinds.
#[test]
fn preserve_raw_binaries_leaves_archive_paths_untouched() {
    let worktree = TempDir::new().unwrap();
    let dest = TempDir::new().unwrap();
    let triple = "aarch64-apple-darwin";
    let bin_rel = format!(".det-tmp/target/{triple}/release/cfgd");
    std::fs::create_dir_all(
        worktree
            .path()
            .join(format!(".det-tmp/target/{triple}/release")),
    )
    .unwrap();
    std::fs::write(worktree.path().join(&bin_rel), b"bin").unwrap();

    std::fs::write(
        dest.path().join("artifacts.json"),
        serde_json::to_string_pretty(&serde_json::json!([
            {
                "kind": "archive",
                "name": "cfgd_darwin_arm64.tar.gz",
                "path": "dist/cfgd_darwin_arm64.tar.gz",
                "target": triple,
                "crate_name": "cfgd",
                "metadata": {}
            },
            {
                "kind": "binary",
                "name": "cfgd",
                "path": bin_rel,
                "target": triple,
                "crate_name": "cfgd",
                "metadata": {}
            }
        ]))
        .unwrap(),
    )
    .unwrap();

    preserve_raw_binaries(worktree.path(), dest.path(), &test_log()).unwrap();

    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dest.path().join("artifacts.json")).unwrap())
            .unwrap();
    let arr = manifest.as_array().unwrap();
    let archive = arr.iter().find(|e| e["kind"] == "archive").unwrap();
    assert_eq!(
        archive["path"].as_str().unwrap(),
        "dist/cfgd_darwin_arm64.tar.gz",
        "archive entry must remain untouched"
    );
    let binary = arr.iter().find(|e| e["kind"] == "binary").unwrap();
    assert_eq!(
        binary["path"].as_str().unwrap(),
        format!("dist/{PRESERVED_BIN_SUBDIR}/{triple}/cfgd"),
        "binary entry must be rewritten"
    );
}

/// Absent `<dest>/artifacts.json` is a tolerated no-op (the harness
/// child pipeline may have skipped artifact production altogether
/// for a fixture run).
#[test]
fn preserve_raw_binaries_no_op_when_manifest_absent() {
    let worktree = TempDir::new().unwrap();
    let dest = TempDir::new().unwrap();
    preserve_raw_binaries(worktree.path(), dest.path(), &test_log())
        .expect("missing artifacts.json must not error");
}

/// Two entries sharing `(target, basename)` would silently
/// overwrite each other in `<dest>/<PRESERVED_BIN_SUBDIR>/<triple>/<basename>`
/// and the manifest rewrite would point both at the same path. The
/// function must bail with an error naming both source paths and
/// suggesting the `builds[].binary` disambiguation knob.
#[test]
fn preserve_raw_binaries_bails_on_basename_target_collision() {
    let worktree = TempDir::new().unwrap();
    let dest = TempDir::new().unwrap();
    let triple = "x86_64-unknown-linux-gnu";
    // Two distinct source paths, same basename, same triple.
    let bin_rel_a = format!(".det-tmp/target/{triple}/release/cli");
    let bin_rel_b = format!("xtask-target/{triple}/release/cli");
    let src_a = worktree.path().join(&bin_rel_a);
    let src_b = worktree.path().join(&bin_rel_b);
    std::fs::create_dir_all(src_a.parent().unwrap()).unwrap();
    std::fs::create_dir_all(src_b.parent().unwrap()).unwrap();
    std::fs::write(&src_a, b"cli-from-main").unwrap();
    std::fs::write(&src_b, b"cli-from-xtask").unwrap();

    std::fs::write(
        dest.path().join("artifacts.json"),
        serde_json::to_string_pretty(&serde_json::json!([
            {
                "kind": "binary",
                "name": "cli",
                "path": bin_rel_a,
                "target": triple,
                "crate_name": "main",
                "metadata": {}
            },
            {
                "kind": "binary",
                "name": "cli",
                "path": bin_rel_b,
                "target": triple,
                "crate_name": "xtask",
                "metadata": {}
            }
        ]))
        .unwrap(),
    )
    .unwrap();

    let err = preserve_raw_binaries(worktree.path(), dest.path(), &test_log())
        .expect_err("collision must bail")
        .to_string();
    assert!(
        err.contains(triple) && err.contains("cli") && err.contains("builds[].binary"),
        "error must name the colliding triple+basename and suggest a fix; got: {err}"
    );
    // Source files must reference both paths so the operator can
    // tell which build configs produced the collision.
    assert!(
        err.contains(&src_a.display().to_string()),
        "error must name the first source path; got: {err}"
    );
    assert!(
        err.contains(&src_b.display().to_string()),
        "error must name the second source path; got: {err}"
    );
}

/// `UniversalBinary` entries live UNDER `dist/<crate>_darwin_all/`
/// (written by `stage-build`'s universal step) and are already
/// preserved verbatim by `preserve_dist_tree`. The raw-binary
/// preserver must NOT rewrite their manifest paths — doing so
/// would orphan the original copy under `dist/<crate>_darwin_all/`
/// and double-preserve the bytes under `<PRESERVED_BIN_SUBDIR>/`.
#[test]
fn preserve_raw_binaries_skips_universal_binary_to_avoid_double_preservation() {
    let worktree = TempDir::new().unwrap();
    let dest = TempDir::new().unwrap();
    // The universal artifact already lives under dist/, so the
    // manifest's `path` is `dist/<crate>_darwin_all/<binname>` and
    // there's no separate raw-build source to copy from.
    let uni_path = "dist/cfgd_darwin_all/cfgd";

    std::fs::write(
        dest.path().join("artifacts.json"),
        serde_json::to_string_pretty(&serde_json::json!([
            {
                "kind": "universal_binary",
                "name": "cfgd",
                "path": uni_path,
                "target": "darwin-universal",
                "crate_name": "cfgd",
                "metadata": {}
            }
        ]))
        .unwrap(),
    )
    .unwrap();

    preserve_raw_binaries(worktree.path(), dest.path(), &test_log())
        .expect("preserve must succeed even with only a UniversalBinary entry");

    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dest.path().join("artifacts.json")).unwrap())
            .unwrap();
    let entry = &manifest.as_array().unwrap()[0];
    assert_eq!(
        entry["path"].as_str().unwrap(),
        uni_path,
        "UniversalBinary manifest path must remain untouched (preserve_dist_tree owns it)"
    );
    // The mirror subdir must NOT exist — no copy happened for the
    // universal entry.
    assert!(
        !dest
            .path()
            .join(PRESERVED_BIN_SUBDIR)
            .join("darwin-universal")
            .exists(),
        "no <PRESERVED_BIN_SUBDIR>/darwin-universal copy may exist; the universal \
         entry must round-trip via preserve_dist_tree only"
    );
}

/// Library / Header / CArchive / CShared / Wasm outputs live at
/// `target/<triple>/release/<file>` exactly like raw binaries (see
/// `stage-build/src/run.rs` for the Wasm + Library branches). They
/// must therefore travel through the same preserve path so
/// publish-only's `SignStage` and downstream consumers see them.
#[test]
fn preserve_raw_binaries_extends_kind_set_to_library_header_carchive_cshared_wasm() {
    let worktree = TempDir::new().unwrap();
    let dest = TempDir::new().unwrap();
    let triple = "x86_64-unknown-linux-gnu";

    // One artifact per extended kind, each at a distinct source
    // file so the collision guard doesn't fire.
    let cases = [
        ("library", "libfoo.so"),
        ("header", "foo.h"),
        ("c_archive", "libfoo.a"),
        ("c_shared", "libfoo_shared.so"),
        ("wasm", "foo.wasm"),
    ];

    let mut entries: Vec<serde_json::Value> = Vec::new();
    for (kind, basename) in cases.iter() {
        let rel = format!(".det-tmp/target/{triple}/release/{basename}");
        let abs = worktree.path().join(&rel);
        std::fs::create_dir_all(abs.parent().unwrap()).unwrap();
        std::fs::write(&abs, format!("bytes-of-{basename}")).unwrap();
        entries.push(serde_json::json!({
            "kind": kind,
            "name": basename,
            "path": rel,
            "target": triple,
            "crate_name": "foo",
            "metadata": {}
        }));
    }
    std::fs::write(
        dest.path().join("artifacts.json"),
        serde_json::to_string_pretty(&serde_json::json!(entries)).unwrap(),
    )
    .unwrap();

    preserve_raw_binaries(worktree.path(), dest.path(), &test_log())
        .expect("preserve_raw_binaries must accept all extended kinds");

    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dest.path().join("artifacts.json")).unwrap())
            .unwrap();
    let arr = manifest.as_array().unwrap();
    for (kind, basename) in cases.iter() {
        let copied = dest
            .path()
            .join(PRESERVED_BIN_SUBDIR)
            .join(triple)
            .join(basename);
        assert!(
            copied.is_file(),
            "{kind} artifact `{basename}` must be mirrored under \
             <PRESERVED_BIN_SUBDIR>/<triple>/; missing {}",
            copied.display()
        );
        let entry = arr.iter().find(|e| e["kind"] == *kind).unwrap();
        assert_eq!(
            entry["path"].as_str().unwrap(),
            format!("dist/{PRESERVED_BIN_SUBDIR}/{triple}/{basename}"),
            "{kind} entry must have its manifest path rewritten"
        );
    }
}

/// `preserve_dist_tree` copies the full `dist/` tree verbatim, including
/// `dist/makeself/<id>/<arch>/` staging directories. Per-arch files with
/// the same basename (e.g. `anodizer`) are keyed by their dist-root-
/// relative path in the hash map, so they are distinct entries and the
/// manifest carries correct hash/path pairs. The band-aid that filtered
/// `makeself/` is gone; the root-cause key collision is fixed instead.
#[test]
fn preserve_dist_tree_includes_makeself_per_arch_dirs() {
    let src_root = TempDir::new().unwrap();
    let dest_root = TempDir::new().unwrap();
    let dist = src_root.path().join("dist");
    // Shippable .run lives under dist/linux/ — must be preserved.
    std::fs::create_dir_all(dist.join("linux")).unwrap();
    std::fs::write(
        dist.join("linux")
            .join("anodizer-0.3.0-linux-amd64-installer.run"),
        b"shippable .run bytes",
    )
    .unwrap();
    // Two per-arch staging dirs sharing a basename — both must be preserved.
    for arch in &["linux_amd64", "linux_arm64"] {
        let stage_dir = dist.join("makeself").join("default").join(arch);
        std::fs::create_dir_all(&stage_dir).unwrap();
        std::fs::write(stage_dir.join("anodizer"), format!("staging-{}", arch)).unwrap();
        std::fs::write(stage_dir.join("makeself-install.sh"), b"install").unwrap();
    }

    preserve_dist_tree(src_root.path(), dest_root.path()).expect("preserve_dist_tree must succeed");

    assert!(
        dest_root
            .path()
            .join("linux/anodizer-0.3.0-linux-amd64-installer.run")
            .exists(),
        "shippable .run must survive preservation",
    );
    // Per-arch staging files are now preserved — the relative-path key
    // prevents the hash-map collision that the old band-aid worked around.
    assert!(
        dest_root
            .path()
            .join("makeself/default/linux_amd64/anodizer")
            .exists(),
        "makeself/linux_amd64/anodizer must be preserved",
    );
    assert!(
        dest_root
            .path()
            .join("makeself/default/linux_arm64/anodizer")
            .exists(),
        "makeself/linux_arm64/anodizer must be preserved",
    );
}

/// End-to-end multi-arch contract: threads a same-basename multi-arch
/// fixture through the full pipeline (discover_artifacts → hash_artifacts
/// → build a DeterminismReport carrying those rows → preserve_dist_tree →
/// write_preserved_dist_context → read context.json back) and asserts
/// that BOTH per-arch entries end up in the manifest carrying the hashes
/// the harness recorded (not freshly re-hashed against disk). Catches a
/// key-contract drift between the hashing layer and the preservation
/// lookup that the piece-wise tests cannot.
#[test]
fn multi_arch_round_trip_preserves_distinct_hashes_from_report() {
    use super::super::artifacts::{discover_artifacts, hash_artifacts};

    let wt = TempDir::new().unwrap();
    let dest = TempDir::new().unwrap();

    // Two arch dirs, both containing a file named `anodizer` with
    // distinct bytes. Plus a top-level dist artifact for good measure.
    let dist = wt.path().join("dist");
    std::fs::create_dir_all(dist.join("makeself/default/linux_amd64")).unwrap();
    std::fs::create_dir_all(dist.join("makeself/default/linux_arm64")).unwrap();
    std::fs::write(
        dist.join("makeself/default/linux_amd64/anodizer"),
        b"amd64-bytes-original",
    )
    .unwrap();
    std::fs::write(
        dist.join("makeself/default/linux_arm64/anodizer"),
        b"arm64-bytes-original",
    )
    .unwrap();

    // Drive the real pipeline: discover → hash.
    let paths = discover_artifacts(wt.path()).unwrap();
    let hash_map = hash_artifacts(wt.path(), &paths).unwrap();
    let amd64_key = "makeself/default/linux_amd64/anodizer";
    let arm64_key = "makeself/default/linux_arm64/anodizer";
    let amd64_hash = hash_map[amd64_key].hash.clone();
    let arm64_hash = hash_map[arm64_key].hash.clone();
    assert_ne!(
        amd64_hash, arm64_hash,
        "fixture must produce distinct hashes"
    );

    // Synthesize the report `Harness::build_report` would emit: one row
    // per map entry, `name` = the map key, `path` = the dist-prefixed
    // relative path.
    let mut report = empty_report("e2e-commit");
    for (key, info) in &hash_map {
        report.artifacts.push(ArtifactRow {
            name: key.clone(),
            path: format!("dist/{}", key),
            size_bytes: info.size_bytes,
            stage: info.stage.clone(),
            deterministic: true,
            nondeterministic_reason: None,
            hash: Some(info.hash.clone()),
            hashes: vec![],
        });
    }

    // Run the preservation pipeline against the real wt → dest copy.
    preserve_dist_tree(wt.path(), dest.path()).expect("preserve_dist_tree");

    // Tamper with the preserved arm64 bytes AFTER the report was built.
    // If `write_preserved_dist_context` re-hashes from disk instead of
    // pulling from the report, the recorded hash will diverge from
    // `arm64_hash` and the assertion below will fail.
    std::fs::write(
        dest.path().join("makeself/default/linux_arm64/anodizer"),
        b"arm64-bytes-MUTATED",
    )
    .unwrap();

    write_preserved_dist_context(
        dest.path(),
        ContextInputs {
            report: &report,
            harness_targets: None,
            version_hint: "0.0.0-fixture",
            selection: &[],
        },
        &test_log(),
    )
    .expect("write_preserved_dist_context");

    // Read back and assert both arch entries carry the REPORT's hash.
    let ctx: PreservedDistContext =
        serde_json::from_slice(&std::fs::read(dest.path().join("context.json")).unwrap()).unwrap();
    let amd64_entry = ctx
        .artifacts
        .iter()
        .find(|a| a.path == amd64_key)
        .unwrap_or_else(|| panic!("amd64 entry missing in {:?}", ctx.artifacts));
    let arm64_entry = ctx
        .artifacts
        .iter()
        .find(|a| a.path == arm64_key)
        .unwrap_or_else(|| panic!("arm64 entry missing in {:?}", ctx.artifacts));
    assert_eq!(
        amd64_entry.sha256, amd64_hash,
        "amd64 entry must carry the harness-recorded hash"
    );
    assert_eq!(
        arm64_entry.sha256, arm64_hash,
        "arm64 entry must carry the harness-recorded hash even after \
         the bytes on disk were tampered with — proves the lookup hit \
         the report instead of re-hashing"
    );
}

/// The streaming hasher matches the canonical `sha256:<hex>` shape
/// and reports the correct byte count for a file larger than the
/// 64 KiB read buffer — exercises the multi-chunk read loop so a
/// regression that loses bytes between iterations is caught.
#[test]
fn hash_file_streaming_handles_multi_chunk_files() {
    let tmp = TempDir::new().unwrap();
    // 64 KiB + 1 byte → forces a second read iteration.
    let body = vec![0xAB_u8; 64 * 1024 + 1];
    let p = tmp.path().join("big.bin");
    std::fs::write(&p, &body).unwrap();
    let (sha, size) = hash_file_streaming(&p).unwrap();
    assert_eq!(size, body.len() as u64);
    assert!(sha.starts_with("sha256:"));
    // Spot-check against a freshly-computed digest.
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(&body);
    assert_eq!(
        sha,
        format!(
            "sha256:{}",
            anodizer_core::hashing::hex_lower(&h.finalize())
        )
    );
}

// Per-crate subdir layout tests

/// When the harness computes an effective_preserve_dest of `<base>/<crate>/`
/// and calls write_preserved_dist_context with that dest, context.json
/// must end up in `<base>/<crate>/context.json` (not at the flat root).
/// This test simulates that call — the subdir computation is in mod.rs;
/// the write itself is what is tested: it ends up in whatever dest is passed.
#[test]
fn write_context_in_subdir_when_called_with_subdir_dest() {
    let tmp = TempDir::new().unwrap();
    let dest = tmp.path();
    let subdir = dest.join("my-crate");
    std::fs::create_dir_all(&subdir).unwrap();
    std::fs::write(subdir.join("foo.tar.gz"), b"artifact").unwrap();
    let report = empty_report("abc123");

    write_preserved_dist_context(
        &subdir,
        ContextInputs {
            report: &report,
            harness_targets: None,
            version_hint: "1.0.0",
            selection: &[],
        },
        &test_log(),
    )
    .expect("write_preserved_dist_context into subdir");

    let subdir_context = subdir.join("context.json");
    assert!(
        subdir_context.exists(),
        "context.json must be written into the subdir passed as dest"
    );
    assert!(
        !dest.join("context.json").exists(),
        "context.json must NOT appear at the flat root when dest is a subdir"
    );

    let ctx: PreservedDistContext =
        serde_json::from_slice(&std::fs::read(&subdir_context).unwrap()).unwrap();
    assert_eq!(ctx.version, "1.0.0");
    assert_eq!(ctx.commit, "abc123");
}

/// When called with the flat base dest (no crate_name subdir), context.json
/// ends up at the flat root as before.
#[test]
fn write_context_flat_when_called_with_base_dest() {
    let tmp = TempDir::new().unwrap();
    let dest = tmp.path();
    std::fs::write(dest.join("foo.tar.gz"), b"artifact").unwrap();
    let report = empty_report("deadbeef");

    write_preserved_dist_context(
        dest,
        ContextInputs {
            report: &report,
            harness_targets: None,
            version_hint: "2.0.0",
            selection: &[],
        },
        &test_log(),
    )
    .expect("write_preserved_dist_context at flat root");

    assert!(
        dest.join("context.json").exists(),
        "context.json must be at flat root when dest is the base"
    );
}

#[test]
fn preserve_bails_on_non_empty_non_manifest_dest() {
    let worktree = TempDir::new().unwrap();
    std::fs::create_dir_all(worktree.path().join("dist")).unwrap();
    let dest = TempDir::new().unwrap();
    // Operator fat-fingered --preserve-dist at a real directory full
    // of data with no preserved-dist manifest.
    std::fs::write(dest.path().join("important.txt"), b"do not delete").unwrap();
    std::fs::create_dir_all(dest.path().join("src")).unwrap();

    let err = preserve_dist_tree(worktree.path(), dest.path())
        .expect_err("must refuse to wipe a non-empty, non-manifest dest");
    let msg = err.to_string();
    assert!(
        msg.contains("refusing to wipe") && msg.contains("empty or non-existent"),
        "error must be actionable: {msg}"
    );
    assert!(
        dest.path().join("important.txt").exists(),
        "operator data must survive the bail"
    );
}

#[test]
fn preserve_allows_empty_dest() {
    let worktree = TempDir::new().unwrap();
    std::fs::create_dir_all(worktree.path().join("dist")).unwrap();
    let dest = TempDir::new().unwrap(); // exists but empty
    preserve_dist_tree(worktree.path(), dest.path())
        .expect("empty dest is the normal case and must be allowed");
}

#[test]
fn preserve_allows_prior_preserve_target() {
    let worktree = TempDir::new().unwrap();
    std::fs::create_dir_all(worktree.path().join("dist")).unwrap();
    let dest = TempDir::new().unwrap();
    // A prior preserve target carries the manifest; re-preserving is
    // intended and idempotent, so it must be allowed to overwrite.
    std::fs::write(dest.path().join("context.json"), b"{}").unwrap();
    std::fs::write(dest.path().join("stale.tar.gz"), b"old").unwrap();
    preserve_dist_tree(worktree.path(), dest.path())
        .expect("a prior preserve target must be overwritable");
    assert!(
        !dest.path().join("stale.tar.gz").exists(),
        "stale bytes from the prior preserve must be cleared"
    );
}

/// The context of a preserved dist and of a `--prepare` dist holds, for
/// each deb, rpm, apk and source rpm the artifacts manifest lists, the
/// digest of the package without its embedded signature, and no such
/// field for any other file.
#[test]
fn the_context_holds_the_signature_free_digest_of_each_listed_package() {
    use anodizer_core::artifact::{Artifact, ArtifactKind, ArtifactRegistry};
    use anodizer_core::package_signature::{PackageFormat, unsigned_sha256};
    use anodizer_core::test_helpers::package_signing::package_fixture;

    for prepared in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("dist");
        std::fs::create_dir_all(dest.join("linux")).unwrap();
        let files = [
            (
                "linux/app.deb",
                "signed.deb",
                ArtifactKind::LinuxPackage,
                "deb",
                Some(PackageFormat::Deb),
            ),
            (
                "linux/app.rpm",
                "signed.rpm",
                ArtifactKind::LinuxPackage,
                "rpm",
                Some(PackageFormat::Rpm),
            ),
            (
                "linux/app.apk",
                "signed.apk",
                ArtifactKind::LinuxPackage,
                "apk",
                Some(PackageFormat::Apk),
            ),
            // A file that reads as a deb and is listed as a library.
            (
                "linux/libapp.a",
                "signed.deb",
                ArtifactKind::Library,
                "deb",
                None,
            ),
        ];
        let mut registry = ArtifactRegistry::new();
        for (rel, fixture, kind, format, _) in &files {
            std::fs::write(dest.join(rel), package_fixture(fixture)).unwrap();
            registry.add(Artifact {
                kind: *kind,
                name: String::new(),
                // The build's manifest names its files under `./dist`.
                path: std::path::PathBuf::from("./dist").join(rel),
                target: Some("x86_64-unknown-linux-gnu".to_string()),
                crate_name: "app".to_string(),
                metadata: std::collections::HashMap::from([(
                    "format".to_string(),
                    format.to_string(),
                )]),
                size: None,
            });
        }
        std::fs::write(
            dest.join(anodizer_core::dist::ARTIFACTS_JSON),
            serde_json::to_string(&registry.to_artifacts_json().unwrap()).unwrap(),
        )
        .unwrap();

        let log = StageLogger::new("determinism", anodizer_core::log::Verbosity::Quiet);
        if prepared {
            write_prepared_dist_context(&dest, "abc", "1.0.0", &[], &log).unwrap();
        } else {
            let build = Build::Determinism {
                rows: &[],
                targets: None,
            };
            write_dist_context(&dest, build, "abc", "1.0.0", &[], &log).unwrap();
        }
        let text = std::fs::read_to_string(dest.join("context.json")).unwrap();
        let ctx: PreservedDistContext = serde_json::from_str(&text).unwrap();
        assert_eq!(ctx.determinism_build, !prepared);
        assert_eq!(
            text.contains("\"determinism_build\""),
            !prepared,
            "only a determinism build's context carries the marker: {text}"
        );
        for (rel, fixture, _, _, format) in &files {
            let entry = ctx.artifacts.iter().find(|a| a.path == *rel).unwrap();
            let want = format.map(|f| {
                format!(
                    "sha256:{}",
                    unsigned_sha256(f, &package_fixture(fixture)).unwrap()
                )
            });
            assert_eq!(entry.unsigned_sha256, want, "{rel} prepared={prepared}");
        }
        assert_eq!(
            text.matches("\"unsigned_sha256\"").count(),
            3,
            "a file that is no package carries no such key: {text}"
        );
    }
}
