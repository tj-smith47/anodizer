use std::fs;
use std::path::PathBuf;

use tempfile::TempDir;

use anodizer_core::artifact::{Artifact, ArtifactKind};
use anodizer_core::config::{
    AttestationArtifactKind, AttestationConfig, AttestationMode, CrateConfig,
};
use anodizer_core::stage::Stage;
use anodizer_core::test_helpers::TestContextBuilder;

use super::*;

fn crate_cfg(name: &str) -> CrateConfig {
    CrateConfig {
        name: name.to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        ..Default::default()
    }
}

/// Register an on-disk artifact with the given kind/name/crate. Returns its path.
fn add_artifact(
    ctx: &mut anodizer_core::context::Context,
    dist: &std::path::Path,
    kind: ArtifactKind,
    name: &str,
    crate_name: &str,
    bytes: &[u8],
) -> PathBuf {
    let path = dist.join(name);
    fs::write(&path, bytes).unwrap();
    ctx.artifacts.add(Artifact {
        kind,
        name: name.to_string(),
        path: path.clone(),
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: crate_name.to_string(),
        metadata: Default::default(),
        size: None,
    });
    path
}

fn attest_config(
    mode: AttestationMode,
    artifacts: Option<Vec<AttestationArtifactKind>>,
) -> AttestationConfig {
    AttestationConfig {
        enabled: true,
        mode: Some(mode),
        artifacts,
        skip: None,
    }
}

// subjects mode

/// subjects mode writes `dist/attestation-subjects.json` whose digests are the
/// SAME sha256 stage-checksum computed (rule #11: derive, don't recompute
/// independently). Asserts the manifest digest equals the artifact's `.sha256`
/// sidecar produced by the real ChecksumStage.
#[test]
fn subjects_manifest_digest_equals_checksum_sidecar() {
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![crate_cfg("myapp")])
        .build();
    ctx.config.attestations = Some(attest_config(AttestationMode::Subjects, None));

    let archive = add_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::Archive,
        "myapp-1.0.0-linux-amd64.tar.gz",
        "myapp",
        b"the archive bytes",
    );

    // Run the REAL checksum stage so `sha256` ends up in artifact metadata and a
    // combined `checksums.txt` exists, then attest.
    anodizer_stage_checksum::ChecksumStage
        .run(&mut ctx)
        .unwrap();
    AttestStage.run(&mut ctx).unwrap();

    let manifest_path = dist.join(AttestationConfig::SUBJECTS_MANIFEST_NAME);
    assert!(manifest_path.exists(), "subjects manifest must exist");

    let subjects: Vec<Subject> =
        serde_json::from_slice(&fs::read(&manifest_path).unwrap()).unwrap();

    // The archive subject's digest must equal the independently-computed
    // sha256 of the same file on disk (which is what the checksum stage wrote).
    let expected = anodizer_core::hashing::sha256_file(&archive).unwrap();
    let archive_subject = subjects
        .iter()
        .find(|s| s.name == "myapp-1.0.0-linux-amd64.tar.gz")
        .expect("archive subject present");
    assert_eq!(
        archive_subject.digest.sha256, expected,
        "manifest digest must be the reused checksum-stage sha256, not a divergent value"
    );

    // The combined checksums file is merged with the copy a live release
    // holds, so its bytes depend on which crates ran first; the archive it
    // lists is the subject.
    assert!(
        !subjects
            .iter()
            .any(|s| s.name == "myapp_1.0.0_checksums.txt"),
        "the combined checksums file is no subject: {subjects:?}"
    );
}

/// The `artifacts:` filter selects only the configured kinds. With
/// `artifacts: [archive]`, a registered binary and checksum must NOT appear.
#[test]
fn subjects_artifacts_filter_includes_only_selected_kinds() {
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![crate_cfg("myapp")])
        .build();
    ctx.config.attestations = Some(attest_config(
        AttestationMode::Subjects,
        Some(vec![AttestationArtifactKind::Archive]),
    ));

    add_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::Archive,
        "app.tar.gz",
        "myapp",
        b"archive",
    );
    add_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::UploadableBinary,
        "app-binary",
        "myapp",
        b"binary",
    );
    add_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::Checksum,
        "checksums.txt",
        "myapp",
        b"hash  app.tar.gz\n",
    );

    AttestStage.run(&mut ctx).unwrap();

    let subjects: Vec<Subject> = serde_json::from_slice(
        &fs::read(dist.join(AttestationConfig::SUBJECTS_MANIFEST_NAME)).unwrap(),
    )
    .unwrap();
    let names: Vec<&str> = subjects.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["app.tar.gz"], "only archive kind selected");
}

/// Each selected kind maps correctly: binary and checksum included when
/// configured.
#[test]
fn subjects_filter_includes_binary_and_checksum_when_selected() {
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![crate_cfg("myapp")])
        .build();
    ctx.config.attestations = Some(attest_config(
        AttestationMode::Subjects,
        Some(vec![
            AttestationArtifactKind::Binary,
            AttestationArtifactKind::Checksum,
        ]),
    ));

    add_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::Archive,
        "app.tar.gz",
        "myapp",
        b"archive",
    );
    add_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::UploadableBinary,
        "app-binary",
        "myapp",
        b"binary",
    );
    add_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::Checksum,
        "checksums.txt",
        "myapp",
        b"hash  app.tar.gz\n",
    );

    AttestStage.run(&mut ctx).unwrap();

    let subjects: Vec<Subject> = serde_json::from_slice(
        &fs::read(dist.join(AttestationConfig::SUBJECTS_MANIFEST_NAME)).unwrap(),
    )
    .unwrap();
    let names: std::collections::BTreeSet<&str> =
        subjects.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        names,
        ["app-binary", "checksums.txt"].into_iter().collect(),
        "binary + checksum selected, archive excluded"
    );
}

/// Default mode (no `mode:` set) is subjects — it writes the manifest, not the
/// in-toto statement.
#[test]
fn default_mode_writes_subjects_manifest_not_statement() {
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![crate_cfg("myapp")])
        .build();
    // enabled but mode unset → defaults to subjects.
    ctx.config.attestations = Some(AttestationConfig {
        enabled: true,
        mode: None,
        artifacts: None,
        skip: None,
    });

    add_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::Archive,
        "app.tar.gz",
        "myapp",
        b"archive",
    );

    AttestStage.run(&mut ctx).unwrap();

    assert!(
        dist.join(AttestationConfig::SUBJECTS_MANIFEST_NAME)
            .exists(),
        "default mode must produce the subjects manifest"
    );
    assert!(
        !dist.join(AttestationConfig::STATEMENT_NAME).exists(),
        "default mode must NOT produce an in-toto statement"
    );
}

/// `enabled: false` (and a missing block) are no-ops: no files, no artifacts.
#[test]
fn disabled_is_noop() {
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![crate_cfg("myapp")])
        .build();
    ctx.config.attestations = Some(AttestationConfig {
        enabled: false,
        ..Default::default()
    });

    add_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::Archive,
        "app.tar.gz",
        "myapp",
        b"archive",
    );

    AttestStage.run(&mut ctx).unwrap();

    assert!(
        !dist
            .join(AttestationConfig::SUBJECTS_MANIFEST_NAME)
            .exists()
    );
    assert!(
        ctx.artifacts.by_kind(ArtifactKind::Metadata).is_empty(),
        "disabled attestation must not register any manifest artifact"
    );
}

/// A missing `attestations:` block is a no-op.
#[test]
fn missing_block_is_noop() {
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![crate_cfg("myapp")])
        .build();

    add_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::Archive,
        "app.tar.gz",
        "myapp",
        b"archive",
    );

    AttestStage.run(&mut ctx).unwrap();
    assert!(
        !dist
            .join(AttestationConfig::SUBJECTS_MANIFEST_NAME)
            .exists()
    );
}

// emit mode

/// emit mode writes a valid in-toto v1 statement: correct `_type`,
/// `predicateType = slsa provenance v1`, and `subject[].digest.sha256`
/// matching the artifact's actual sha256. The statement is registered as an
/// `UploadableFile` so the existing sign + release stages handle it.
#[test]
fn emit_writes_valid_intoto_statement_with_matching_digests() {
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.2.3")
        .dist(dist.clone())
        .crates(vec![crate_cfg("myapp")])
        .build();
    ctx.config.attestations = Some(attest_config(
        AttestationMode::Emit,
        Some(vec![AttestationArtifactKind::Archive]),
    ));

    let archive = add_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::Archive,
        "app.tar.gz",
        "myapp",
        b"the archive bytes for emit",
    );

    AttestStage.run(&mut ctx).unwrap();

    let stmt_path = dist.join(AttestationConfig::STATEMENT_NAME);
    assert!(stmt_path.exists(), "in-toto statement must exist");

    let v: serde_json::Value =
        serde_json::from_slice(&fs::read(&stmt_path).unwrap()).expect("statement is valid JSON");

    assert_eq!(v["_type"], "https://in-toto.io/Statement/v1");
    assert_eq!(v["predicateType"], "https://slsa.dev/provenance/v1");
    assert_eq!(
        v["predicate"]["buildDefinition"]["externalParameters"]["tag"],
        "v1.2.3"
    );

    let subjects = v["subject"].as_array().expect("subject array");
    assert_eq!(subjects.len(), 1);
    let expected = anodizer_core::hashing::sha256_file(&archive).unwrap();
    assert_eq!(subjects[0]["name"], "app.tar.gz");
    assert_eq!(subjects[0]["digest"]["sha256"], expected);

    // The statement is an UploadableFile so the existing `signs:` loop signs
    // it and stage-release uploads it — no new signing/upload path.
    let uploadable: Vec<_> = ctx
        .artifacts
        .by_kind(ArtifactKind::UploadableFile)
        .into_iter()
        .filter(|a| a.metadata.get("attestation_statement").map(String::as_str) == Some("true"))
        .collect();
    assert_eq!(
        uploadable.len(),
        1,
        "emit-mode statement must register as exactly one UploadableFile artifact"
    );
}

/// The emit-mode statement is signed by the EXISTING sign stage with no new
/// signing path: a `signs: [{artifacts: all}]` config produces a `.sig` for
/// the statement when AttestStage runs before SignStage. Uses `cmd: cp` so no
/// real cosign/gpg is needed — proves only that the statement is fed to the
/// generic `signs:` loop as an uploadable artifact.
#[test]
fn emit_statement_is_signed_by_existing_sign_stage() {
    use anodizer_core::signing::SignConfig;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.2.3")
        .dist(dist.clone())
        // The generic `signs:` loop, with a stand-in command that writes the
        // signature output. `{{ .Artifact }}` / `{{ .Signature }}` are the
        // sign-arg placeholders; `cp` copies the artifact to its `.sig` path.
        .signs(vec![SignConfig {
            artifacts: Some("all".to_string()),
            cmd: Some("cp".to_string()),
            args: Some(vec![
                "{{ .Artifact }}".to_string(),
                "{{ .Signature }}".to_string(),
            ]),
            ..Default::default()
        }])
        .crates(vec![crate_cfg("myapp")])
        .build();
    ctx.config.attestations = Some(attest_config(
        AttestationMode::Emit,
        Some(vec![AttestationArtifactKind::Archive]),
    ));

    add_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::Archive,
        "app.tar.gz",
        "myapp",
        b"archive bytes",
    );

    // Pipeline order: Attest BEFORE Sign, so the statement is in the registry
    // when the existing sign loop runs.
    AttestStage.run(&mut ctx).unwrap();
    anodizer_stage_sign::SignStage.run(&mut ctx).unwrap();

    let sig = dist.join(format!("{}.sig", AttestationConfig::STATEMENT_NAME));
    assert!(
        sig.exists(),
        "the existing sign stage must produce a .sig for the in-toto statement: {:?}",
        sig
    );
}

// workspace per-crate (no clobber)

/// In workspace per-crate mode (multiple published crates in one run), each
/// crate's subjects manifest is written under a crate-prefixed name so they
/// don't clobber, and each covers only its own crate's artifacts.
#[test]
fn workspace_per_crate_manifests_do_not_clobber() {
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("ws")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![crate_cfg("alpha"), crate_cfg("beta")])
        .build();
    ctx.config.attestations = Some(attest_config(
        AttestationMode::Subjects,
        Some(vec![AttestationArtifactKind::Archive]),
    ));

    add_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::Archive,
        "alpha.tar.gz",
        "alpha",
        b"alpha archive",
    );
    add_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::Archive,
        "beta.tar.gz",
        "beta",
        b"beta archive",
    );

    AttestStage.run(&mut ctx).unwrap();

    // Bare name must NOT be used in multi-crate mode.
    assert!(
        !dist
            .join(AttestationConfig::SUBJECTS_MANIFEST_NAME)
            .exists(),
        "multi-crate mode must use crate-prefixed manifest names"
    );

    let alpha_manifest = dist.join(format!(
        "alpha.{}",
        AttestationConfig::SUBJECTS_MANIFEST_NAME
    ));
    let beta_manifest = dist.join(format!(
        "beta.{}",
        AttestationConfig::SUBJECTS_MANIFEST_NAME
    ));
    assert!(alpha_manifest.exists(), "alpha manifest present");
    assert!(beta_manifest.exists(), "beta manifest present");

    let alpha_subjects: Vec<Subject> =
        serde_json::from_slice(&fs::read(&alpha_manifest).unwrap()).unwrap();
    let beta_subjects: Vec<Subject> =
        serde_json::from_slice(&fs::read(&beta_manifest).unwrap()).unwrap();

    assert_eq!(
        alpha_subjects.iter().map(|s| &s.name).collect::<Vec<_>>(),
        vec!["alpha.tar.gz"],
        "alpha manifest covers only alpha's artifacts"
    );
    assert_eq!(
        beta_subjects.iter().map(|s| &s.name).collect::<Vec<_>>(),
        vec!["beta.tar.gz"],
        "beta manifest covers only beta's artifacts"
    );
}

/// A workspace with a lib-only member (produces no artifacts) plus one binary
/// crate must NOT warn about the lib crate, and must treat the run as
/// single-crate (bare manifest name) because only one crate contributes
/// attestable output — the lib crate is excluded from the effective set.
#[test]
fn lib_only_crate_neither_warns_nor_inflates_multi_crate() {
    use anodizer_core::log::LogCapture;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("ws")
        .tag("v1.0.0")
        .dist(dist.clone())
        // `corelib` is a lib-only member: it registers no artifacts.
        .crates(vec![crate_cfg("corelib"), crate_cfg("app")])
        .build();
    let cap = LogCapture::new();
    ctx.with_log_capture(cap.clone());
    ctx.config.attestations = Some(attest_config(
        AttestationMode::Subjects,
        Some(vec![AttestationArtifactKind::Archive]),
    ));
    // Only `app` produces an artifact; `corelib` produces none.
    add_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::Archive,
        "app.tar.gz",
        "app",
        b"app archive",
    );

    AttestStage.run(&mut ctx).unwrap();

    // No spurious "no artifacts matched" warn for the lib-only crate.
    assert_eq!(
        cap.warn_count(),
        0,
        "lib-only crate must not draw an empty-match warn: {:?}",
        cap.warn_messages()
    );
    // Only one crate contributes output → single-crate (bare) naming, NOT a
    // crate-prefixed name (which would mean `corelib` inflated multi_crate).
    assert!(
        dist.join(AttestationConfig::SUBJECTS_MANIFEST_NAME)
            .exists(),
        "single effective crate must use the bare manifest name"
    );
    assert!(
        !dist
            .join(format!("app.{}", AttestationConfig::SUBJECTS_MANIFEST_NAME))
            .exists(),
        "must not crate-prefix when only one crate is effective"
    );
}

/// The in-toto statement is byte-deterministic for the same inputs (no clock
/// reads): two builds of the same tag + subjects produce identical bytes.
#[test]
fn statement_is_byte_deterministic() {
    let subjects = vec![Subject {
        name: "app.tar.gz".to_string(),
        digest: SubjectDigest {
            sha256: "abc123".to_string(),
        },
    }];
    let a =
        serialize_statement(&InTotoStatement::new(subjects.clone(), "v1.0.0", "1.0.0")).unwrap();
    let b = serialize_statement(&InTotoStatement::new(subjects, "v1.0.0", "1.0.0")).unwrap();
    assert_eq!(a, b, "statement bytes must be deterministic");
}

// release-uploadable coverage (finding #1)

/// Selecting `package` attests a `.deb` (LinuxPackage) — the gap that left a
/// shipped `.deb` un-attested with no way to select it.
#[test]
fn package_kind_attests_linux_package() {
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![crate_cfg("myapp")])
        .build();
    ctx.config.attestations = Some(attest_config(
        AttestationMode::Subjects,
        Some(vec![AttestationArtifactKind::Package]),
    ));

    add_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::LinuxPackage,
        "myapp_1.0.0_amd64.deb",
        "myapp",
        b"deb bytes",
    );
    // An archive present but NOT selected must be excluded.
    add_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::Archive,
        "app.tar.gz",
        "myapp",
        b"archive",
    );

    AttestStage.run(&mut ctx).unwrap();

    let subjects: Vec<Subject> = serde_json::from_slice(
        &fs::read(dist.join(AttestationConfig::SUBJECTS_MANIFEST_NAME)).unwrap(),
    )
    .unwrap();
    let names: Vec<&str> = subjects.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["myapp_1.0.0_amd64.deb"],
        "only the .deb selected"
    );
}

/// The default (no `artifacts:`) attests the full release-uploadable set
/// together — archive + checksum + sbom + .deb in one manifest — derived from
/// `release_uploadable_kinds()` rather than a hand-curated subset.
#[test]
fn default_attests_all_release_uploadable_kinds_together() {
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![crate_cfg("myapp")])
        .build();
    // enabled, mode + artifacts both omitted → subjects mode, attest everything.
    ctx.config.attestations = Some(AttestationConfig {
        enabled: true,
        mode: None,
        artifacts: None,
        skip: None,
    });

    add_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::Archive,
        "app.tar.gz",
        "myapp",
        b"a",
    );
    add_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::Checksum,
        "checksums.txt",
        "myapp",
        b"c",
    );
    add_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::Sbom,
        "app.sbom.json",
        "myapp",
        b"s",
    );
    add_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::LinuxPackage,
        "app_1.0.0_amd64.deb",
        "myapp",
        b"d",
    );
    // Signatures/certificates are NOT attestable and must be excluded.
    add_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::Signature,
        "app.tar.gz.sig",
        "myapp",
        b"sig",
    );
    add_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::Certificate,
        "app.tar.gz.pem",
        "myapp",
        b"crt",
    );

    AttestStage.run(&mut ctx).unwrap();

    let subjects: Vec<Subject> = serde_json::from_slice(
        &fs::read(dist.join(AttestationConfig::SUBJECTS_MANIFEST_NAME)).unwrap(),
    )
    .unwrap();
    let names: std::collections::BTreeSet<&str> =
        subjects.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "app.tar.gz",
            "app.sbom.json",
            "app_1.0.0_amd64.deb",
            "checksums.txt"
        ]
        .into_iter()
        .collect(),
        "default attests archive+checksum+sbom+deb; signatures/certs excluded"
    );
}

/// emit mode does NOT list the in-toto statement itself as a subject, and
/// subjects mode does NOT list its own manifest — no self-attestation even
/// under the attest-everything default.
#[test]
fn attestation_outputs_are_not_self_attested() {
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![crate_cfg("myapp")])
        .build();
    ctx.config.attestations = Some(AttestationConfig {
        enabled: true,
        mode: Some(AttestationMode::Emit),
        artifacts: None,
        skip: None,
    });

    add_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::Archive,
        "app.tar.gz",
        "myapp",
        b"a",
    );
    // Simulate a prior run's attestation outputs already in the registry
    // (publish-only re-run): they must be excluded from the subject set. The
    // UploadableFile statement is the recursion risk; the Metadata manifest is
    // also excluded.
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::UploadableFile,
        name: AttestationConfig::STATEMENT_NAME.to_string(),
        path: dist.join(AttestationConfig::STATEMENT_NAME),
        target: None,
        crate_name: "myapp".to_string(),
        metadata: std::collections::HashMap::from([(
            "attestation_statement".to_string(),
            "true".to_string(),
        )]),
        size: None,
    });

    AttestStage.run(&mut ctx).unwrap();

    let v: serde_json::Value =
        serde_json::from_slice(&fs::read(dist.join(AttestationConfig::STATEMENT_NAME)).unwrap())
            .unwrap();
    let names: Vec<String> = v["subject"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap().to_string())
        .collect();
    assert!(
        !names.iter().any(|n| n == AttestationConfig::STATEMENT_NAME
            || n == AttestationConfig::SUBJECTS_MANIFEST_NAME),
        "attestation outputs must not appear as their own subjects: {names:?}"
    );
    assert_eq!(
        names,
        vec!["app.tar.gz"],
        "only the real artifact is a subject"
    );
}

/// Enabled but no artifacts match → a WARN fires (not a silent verbose line),
/// so a misconfigured filter can't ship a passing run with zero output.
#[test]
fn empty_match_emits_warn() {
    use anodizer_core::log::LogCapture;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![crate_cfg("myapp")])
        .build();
    let cap = LogCapture::new();
    ctx.with_log_capture(cap.clone());
    // Select `package` but register only an archive → zero matches.
    ctx.config.attestations = Some(attest_config(
        AttestationMode::Subjects,
        Some(vec![AttestationArtifactKind::Package]),
    ));
    add_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::Archive,
        "app.tar.gz",
        "myapp",
        b"a",
    );

    AttestStage.run(&mut ctx).unwrap();

    assert_eq!(cap.warn_count(), 1, "exactly one empty-match warn expected");
    assert!(
        cap.warn_messages()
            .iter()
            .any(|m| m.contains("no artifacts matched") && m.contains("package")),
        "warn must name the empty match and the selected kinds: {:?}",
        cap.warn_messages()
    );
    assert!(
        !dist
            .join(AttestationConfig::SUBJECTS_MANIFEST_NAME)
            .exists(),
        "no manifest written when nothing matched"
    );
}

// dry-run safety (no hashing of unwritten sidecars)

/// Register an artifact whose backing file is NOT on disk and which carries no
/// `sha256` metadata — the shape a checksum sidecar has in a dry-run, where the
/// checksum stage never wrote it. Returns the (absent) path.
fn add_unwritten_artifact(
    ctx: &mut anodizer_core::context::Context,
    dist: &std::path::Path,
    kind: ArtifactKind,
    name: &str,
    crate_name: &str,
) -> PathBuf {
    let path = dist.join(name);
    ctx.artifacts.add(Artifact {
        kind,
        name: name.to_string(),
        path: path.clone(),
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: crate_name.to_string(),
        metadata: Default::default(),
        size: None,
    });
    path
}

/// In dry-run, the checksum stage never writes the `.sha256` sidecar, so an
/// attestable checksum artifact points at a file that does not exist and has no
/// metadata digest. The attest stage must still succeed — substituting the
/// 64-zero placeholder so the manifest renders for validation — rather than
/// hard-failing on a hash of a never-written file.
#[test]
fn dry_run_uses_placeholder_for_unwritten_sidecar() {
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist.clone())
        .dry_run(true)
        .crates(vec![crate_cfg("myapp")])
        .build();
    ctx.config.attestations = Some(attest_config(
        AttestationMode::Subjects,
        Some(vec![AttestationArtifactKind::Checksum]),
    ));

    let sidecar = add_unwritten_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::Checksum,
        "myapp-1.0.0-linux-amd64.tar.gz.sha256",
        "myapp",
    );
    assert!(!sidecar.exists(), "the sidecar must be absent in dry-run");

    // Pre-fix this errored: `resolve_sha256` hashed the nonexistent file.
    let subjects = collect_subjects(
        &ctx,
        "myapp",
        Some(&[AttestationArtifactKind::Checksum]),
        true,
    )
    .expect("dry-run subject collection must not hash unwritten sidecars")
    .0;

    let subject = subjects
        .iter()
        .find(|s| s.name == "myapp-1.0.0-linux-amd64.tar.gz.sha256")
        .expect("the absent sidecar still produces a subject in dry-run");
    assert_eq!(
        subject.digest.sha256,
        "0".repeat(64),
        "an unwritten sidecar gets the 64-zero placeholder digest in dry-run"
    );
}

/// A macOS `.app` bundle is registered as `ArtifactKind::Installer` (one of
/// the default attestable kinds) but lives on disk as a DIRECTORY. The bundle
/// EXISTS, so the dry-run placeholder branch never fires — `resolve_sha256`
/// would die "Is a directory". The bundle must be skipped while a sibling
/// installer FILE is still attested.
#[test]
fn collect_subjects_skips_appbundle_directory() {
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("anodizer")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![crate_cfg("anodizer")])
        .build();

    let app_dir = dist.join("anodizer_amd64.app");
    fs::create_dir_all(app_dir.join("Contents/MacOS")).unwrap();
    fs::write(app_dir.join("Contents/MacOS/anodizer"), b"binary").unwrap();
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Installer,
        name: "anodizer_amd64.app".to_string(),
        path: app_dir,
        target: Some("x86_64-apple-darwin".to_string()),
        crate_name: "anodizer".to_string(),
        metadata: std::collections::HashMap::from([(
            "format".to_string(),
            "appbundle".to_string(),
        )]),
        size: None,
    });

    let msi = add_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::Installer,
        "anodizer_amd64.msi",
        "anodizer",
        b"fake msi content",
    );
    assert!(msi.exists());

    let subjects = collect_subjects(&ctx, "anodizer", None, false)
        .expect("subject collection must not hash a .app directory")
        .0;

    assert!(
        subjects.iter().any(|s| s.name == "anodizer_amd64.msi"),
        "the installer FILE must be attested"
    );
    assert!(
        !subjects.iter().any(|s| s.name == "anodizer_amd64.app"),
        "the .app DIRECTORY must be skipped, not attested"
    );
}

/// The dry-run placeholder must not mask a genuine failure: outside dry-run, a
/// missing file with no metadata digest still returns the hashing error.
#[test]
fn non_dry_run_missing_file_still_errors() {
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![crate_cfg("myapp")])
        .build();
    ctx.config.attestations = Some(attest_config(
        AttestationMode::Subjects,
        Some(vec![AttestationArtifactKind::Checksum]),
    ));

    add_unwritten_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::Checksum,
        "myapp-1.0.0-linux-amd64.tar.gz.sha256",
        "myapp",
    );

    let err = collect_subjects(
        &ctx,
        "myapp",
        Some(&[AttestationArtifactKind::Checksum]),
        false,
    )
    .expect_err("a missing file with no metadata digest must error outside dry-run");
    assert!(
        err.to_string().contains("hashing")
            || err.chain().any(|c| c.to_string().contains("hashing")),
        "the real hashing error must be returned, got: {err:#}"
    );
}

/// `write_output` must report whether it actually wrote: dry-run returns
/// `Ok(false)` and touches no disk, a real write returns `Ok(true)`. The
/// return value is what gates the caller's `wrote …` vs `(dry-run) would write
/// …` status line — a past-tense "wrote" must never be asserted on the
/// no-op path.
#[test]
fn write_output_reports_write_vs_dry_run_skip() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("nested/manifest.json");

    let skipped = write_output(&path, b"payload", true).unwrap();
    assert!(!skipped, "dry-run must return false (nothing written)");
    assert!(!path.exists(), "dry-run must not create the file");

    let wrote = write_output(&path, b"payload", false).unwrap();
    assert!(wrote, "a real write must return true");
    assert_eq!(fs::read(&path).unwrap(), b"payload");
}

/// A `--dry-run` Subjects run registers the manifest artifact but writes no
/// file, so the stage never claims a completed write it did not perform.
#[test]
fn dry_run_registers_manifest_without_writing_file() {
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist.clone())
        .dry_run(true)
        .crates(vec![crate_cfg("myapp")])
        .build();
    ctx.config.attestations = Some(attest_config(
        AttestationMode::Subjects,
        Some(vec![AttestationArtifactKind::Checksum]),
    ));

    add_unwritten_artifact(
        &mut ctx,
        &dist,
        ArtifactKind::Checksum,
        "myapp-1.0.0-linux-amd64.tar.gz.sha256",
        "myapp",
    );

    AttestStage.run(&mut ctx).unwrap();

    assert!(
        !dist
            .join(AttestationConfig::SUBJECTS_MANIFEST_NAME)
            .exists(),
        "dry-run must not write the subjects manifest"
    );
    assert!(
        !ctx.artifacts.by_kind(ArtifactKind::Metadata).is_empty(),
        "dry-run must still register the manifest artifact for the plan"
    );
}

/// `attestations.skip` written as a template is read in each crate's own
/// scope when the crates tag separately, so `eq .Version "1.0.0"` skips core
/// (1.0.0) and keeps app (2.0.0); a single or lockstep run has one version and
/// one verdict for the whole block.
#[test]
fn a_templated_attestation_skip_reads_each_crates_version_in_every_config_mode() {
    use anodizer_core::config::StringOrBool;
    use anodizer_core::context::ContextOptions;
    use anodizer_core::test_helpers::tag_families::{
        SCOPE_MODES, scope_mode_config, scope_mode_ctx, two_family_repo,
    };

    for mode in SCOPE_MODES {
        let repo = two_family_repo();
        let dist = repo.path().join("dist");
        fs::create_dir_all(&dist).unwrap();
        let mut config = scope_mode_config(mode, |_| {});
        config.dist = dist.clone();
        let mut attest = attest_config(
            AttestationMode::Subjects,
            Some(vec![AttestationArtifactKind::Archive]),
        );
        attest.skip = Some(StringOrBool::String(
            r#"{{ eq .Version "1.0.0" }}"#.to_string(),
        ));
        config.attestations = Some(attest);
        let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
        let crates: Vec<String> = ctx.config.crates.iter().map(|c| c.name.clone()).collect();
        for krate in &crates {
            add_artifact(
                &mut ctx,
                &dist,
                ArtifactKind::Archive,
                &format!("{krate}.tar.gz"),
                krate,
                krate.as_bytes(),
            );
        }
        let cap = anodizer_core::log::LogCapture::new();
        ctx.with_log_capture(cap.clone());
        AttestStage.run(&mut ctx).unwrap();
        let mut written: Vec<String> = fs::read_dir(&dist)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(AttestationConfig::SUBJECTS_MANIFEST_NAME))
            .collect();
        written.sort();
        let want: Vec<String> = if mode == "per-crate" {
            vec![format!("app.{}", AttestationConfig::SUBJECTS_MANIFEST_NAME)]
        } else {
            Vec::new()
        };
        assert_eq!(written, want, "{mode}");
        let crate_skips: Vec<String> = ctx
            .skip_memento
            .snapshot()
            .into_iter()
            .filter(|e| e.stage == "attest")
            .map(|e| format!("{} — {}", e.label, e.reason))
            .collect();
        let want_skips: Vec<String> = if mode == "per-crate" {
            vec!["attest for crate 'core' — `skip` condition evaluated truthy".to_string()]
        } else {
            Vec::new()
        };
        assert_eq!(crate_skips, want_skips, "{mode}");
        let crate_lines: Vec<String> = cap
            .all_messages()
            .into_iter()
            .map(|(_, m)| m)
            .filter(|m| m.contains(" for crate '") && m.ends_with("evaluated truthy"))
            .collect();
        let want_lines: Vec<String> = if mode == "per-crate" {
            vec!["skipped attest for crate 'core' — `skip` condition evaluated truthy".to_string()]
        } else {
            Vec::new()
        };
        assert_eq!(crate_lines, want_lines, "{mode}");
    }
}

/// A crate's subjects are the same whether the run selected it alone or with
/// the crates that share its release: the combined checksums file, whose
/// bytes change with the selection, is never one of them.
#[test]
fn a_crates_subjects_do_not_depend_on_the_crates_the_run_selected_in_every_config_mode() {
    let modes: [(&str, Vec<CrateConfig>); 3] = [
        ("single crate", vec![crate_cfg("core")]),
        ("lockstep", vec![crate_cfg("core"), crate_cfg("app")]),
        (
            "per-crate",
            vec![
                CrateConfig {
                    tag_template: Some("core-v{{ .Version }}".to_string()),
                    ..crate_cfg("core")
                },
                CrateConfig {
                    tag_template: Some("app-v{{ .Version }}".to_string()),
                    ..crate_cfg("app")
                },
            ],
        ),
    ];
    let selected = [
        AttestationArtifactKind::Archive,
        AttestationArtifactKind::Checksum,
    ];
    for (mode, crates) in modes {
        let subjects_for = |names: &[&str]| {
            let tmp = TempDir::new().unwrap();
            let dist = tmp.path().join("dist");
            fs::create_dir_all(&dist).unwrap();
            let mut ctx = TestContextBuilder::new()
                .project_name("demo")
                .tag("v1.0.0")
                .dist(dist.clone())
                .crates(crates.clone())
                .build();
            for name in names {
                add_artifact(
                    &mut ctx,
                    &dist,
                    ArtifactKind::Archive,
                    &format!("{name}_1.0.0_linux_amd64.tar.gz"),
                    name,
                    format!("{name} archive").as_bytes(),
                );
            }
            anodizer_stage_checksum::ChecksumStage
                .run(&mut ctx)
                .unwrap();
            assert!(
                ctx.artifacts
                    .all()
                    .iter()
                    .any(anodizer_core::artifact::is_combined_checksum_artifact),
                "{mode}: the checksum stage wrote a combined checksums file"
            );
            collect_subjects(&ctx, "core", Some(&selected), false)
                .unwrap()
                .0
                .into_iter()
                .map(|s| (s.name, s.digest.sha256))
                .collect::<Vec<_>>()
        };
        let partial = subjects_for(&["core"]);
        let full = if crates.len() > 1 {
            subjects_for(&["core", "app"])
        } else {
            subjects_for(&["core"])
        };
        assert_eq!(
            partial, full,
            "{mode}: core's subjects follow the selection"
        );
        assert_eq!(
            partial.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
            ["core_1.0.0_linux_amd64.tar.gz"],
            "{mode}"
        );
    }
}

/// A context of `mode` with attestations on, an archive and a deb per crate.
fn publish_leg(
    mode: &str,
    skip: Option<anodizer_core::config::StringOrBool>,
) -> (
    tempfile::TempDir,
    anodizer_core::context::Context,
    Vec<String>,
) {
    use anodizer_core::context::ContextOptions;
    use anodizer_core::test_helpers::tag_families::{
        scope_mode_config, scope_mode_ctx, two_family_repo,
    };

    let repo = two_family_repo();
    let dist = repo.path().join("dist");
    fs::create_dir_all(&dist).unwrap();
    let mut config = scope_mode_config(mode, |_| {});
    config.dist = dist.clone();
    let mut attest = attest_config(AttestationMode::Subjects, None);
    attest.skip = skip;
    config.attestations = Some(attest);
    let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
    let crates: Vec<String> = ctx.config.crates.iter().map(|c| c.name.clone()).collect();
    for krate in &crates {
        add_artifact(
            &mut ctx,
            &dist,
            ArtifactKind::Archive,
            &format!("{krate}.tar.gz"),
            krate,
            krate.as_bytes(),
        );
        add_artifact(
            &mut ctx,
            &dist,
            ArtifactKind::LinuxPackage,
            &format!("{krate}.deb"),
            krate,
            b"deb",
        );
    }
    (repo, ctx, crates)
}

/// The subject names of every subjects manifest under the dist of `ctx`.
fn subject_names(ctx: &anodizer_core::context::Context) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(&ctx.config.dist)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.to_string_lossy()
                .ends_with(AttestationConfig::SUBJECTS_MANIFEST_NAME)
        })
        .flat_map(|p| {
            serde_json::from_slice::<Vec<Subject>>(&fs::read(p).unwrap())
                .unwrap()
                .into_iter()
                .map(|s| s.name)
        })
        .collect();
    names.sort();
    names
}

/// A publish leg whose package-sign stage signed nothing, since no selected
/// publisher uploads a package, attests no package and says so once; any
/// other run attests the packages.
#[test]
fn a_leg_that_uploads_no_package_leaves_packages_out_of_the_subjects_in_every_config_mode() {
    use anodizer_core::test_helpers::tag_families::SCOPE_MODES;

    for mode in SCOPE_MODES {
        for no_consumer in [true, false] {
            let (_repo, mut ctx, crates) = publish_leg(mode, None);
            ctx.package_sign.no_consumer = no_consumer;
            let cap = anodizer_core::log::LogCapture::new();
            ctx.with_log_capture(cap.clone());
            AttestStage.run(&mut ctx).unwrap();

            let mut want: Vec<String> = crates.iter().map(|c| format!("{c}.tar.gz")).collect();
            if !no_consumer {
                want.extend(crates.iter().map(|c| format!("{c}.deb")));
            }
            want.sort();
            assert_eq!(
                subject_names(&ctx),
                want,
                "{mode} no_consumer={no_consumer}"
            );

            let lines: Vec<String> = cap
                .all_messages()
                .into_iter()
                .map(|(_, m)| m)
                .filter(|m| m.contains("out of the attestation subjects"))
                .collect();
            let want_lines = if no_consumer {
                vec![packages_left_out_line(crates.len())]
            } else {
                Vec::new()
            };
            assert_eq!(lines, want_lines, "{mode} no_consumer={no_consumer}");
        }
    }
    assert_eq!(
        packages_left_out_line(1),
        "left 1 package out of the attestation subjects — no selected publisher uploads a package"
    );
}

/// On a leg that uploads no package, a crate whose only subjects are
/// packages keeps no attestation file: each output the registry names for
/// it is deleted and leaves the registry, however the registry spells its
/// path, so the artifacts manifest the run writes names none.
#[test]
fn a_crate_with_only_packages_keeps_no_attestation_file_on_a_leg_that_uploads_none_in_every_config_mode()
 {
    use anodizer_core::test_helpers::tag_families::SCOPE_MODES;

    for mode in SCOPE_MODES {
        let (_repo, mut ctx, crates) = publish_leg(mode, None);
        drop(ctx.artifacts.set_aside(|a| a.kind == ArtifactKind::Archive));
        let dist = ctx.config.dist.clone();
        // The build's outputs, registered under a path this run would not
        // join itself.
        fs::create_dir_all(dist.join("built")).unwrap();
        let mut stale = Vec::new();
        for krate in &crates {
            let name = format!("{krate}.subjects.json");
            let path = dist.join("built").join(&name);
            fs::write(&path, b"[]\n").unwrap();
            ctx.artifacts
                .add(manifest_artifact(path.clone(), name, krate));
            stale.push(path);
        }
        ctx.package_sign.no_consumer = true;
        AttestStage.run(&mut ctx).unwrap();

        for path in &stale {
            assert!(!path.exists(), "{mode}: {} is deleted", path.display());
        }
        let manifest = ctx.artifacts.to_artifacts_json().unwrap().to_string();
        assert!(
            !manifest.contains("subjects.json") && !manifest.contains("attestation"),
            "{mode}: the manifest names no attestation output: {manifest}"
        );
        assert!(
            !ctx.artifacts.all().iter().any(is_attestation_output),
            "{mode}"
        );
        // The same run again finds nothing to remove and passes.
        AttestStage.run(&mut ctx).unwrap();
    }
}

/// Once a package of the dist was signed again, an attestation file the
/// build wrote and this run does not write again stops the run, naming the
/// file and the config that kept the stage from writing it.
#[test]
fn a_stale_attestation_file_is_refused_once_a_package_was_signed_again_in_every_config_mode() {
    use anodizer_core::config::StringOrBool;
    use anodizer_core::test_helpers::tag_families::SCOPE_MODES;

    for mode in SCOPE_MODES {
        for (skip, enabled, why) in [
            (
                Some(StringOrBool::Bool(true)),
                true,
                "attestations.skip is true",
            ),
            (None, false, "attestations.enabled is false"),
        ] {
            let (_repo, mut ctx, crates) = publish_leg(mode, skip);
            ctx.config.attestations.as_mut().unwrap().enabled = enabled;
            let dist = ctx.config.dist.clone();
            let stale = dist.join(AttestationConfig::SUBJECTS_MANIFEST_NAME);
            fs::write(&stale, b"[]\n").unwrap();
            ctx.artifacts.add(manifest_artifact(
                stale.clone(),
                AttestationConfig::SUBJECTS_MANIFEST_NAME.to_string(),
                &crates[0],
            ));
            // The message names the file as the registry stores it.
            let stale = ctx.artifacts.all().last().unwrap().path.clone();

            // No package was signed again: the build's file is still right.
            AttestStage.run(&mut ctx).unwrap();

            ctx.package_sign.rewritten = vec![dist.join(format!("{}.deb", crates[0]))];
            let err = format!("{:#}", AttestStage.run(&mut ctx).unwrap_err());
            assert_eq!(
                err,
                format!(
                    "attest: {} still names the digests the build recorded, and this run signed \
                     1 package again and did not write it again: {why}. Change that for the \
                     publish run, so it writes the attestation again.",
                    anodizer_core::path_util::display_path(&stale)
                ),
                "{mode}"
            );

            // A dry run says the same as a warning and goes on.
            ctx.options.dry_run = true;
            let cap = anodizer_core::log::LogCapture::new();
            ctx.with_log_capture(cap.clone());
            AttestStage.run(&mut ctx).unwrap();
            let warnings: Vec<String> = cap
                .all_messages()
                .into_iter()
                .map(|(_, m)| m)
                .filter(|m| m.contains("a real run fails here: "))
                .collect();
            assert_eq!(
                warnings,
                [format!("a real run fails here: {err}")],
                "{mode}"
            );
            ctx.options.dry_run = false;
            assert_eq!(off_for(&mut ctx, &crates[0]).unwrap().as_deref(), Some(why));
        }

        // A run that writes the file again passes, whatever the registry held.
        let (_repo, mut ctx, crates) = publish_leg(mode, None);
        let dist = ctx.config.dist.clone();
        ctx.package_sign.rewritten = vec![dist.join(format!("{}.deb", crates[0]))];
        AttestStage.run(&mut ctx).unwrap();
        let outputs: Vec<PathBuf> = ctx
            .artifacts
            .all()
            .iter()
            .filter(|a| is_attestation_output(a))
            .map(|a| a.path.clone())
            .collect();
        assert!(!outputs.is_empty(), "{mode}");
        // A second run finds each file in the registry and writes it again.
        AttestStage.run(&mut ctx).unwrap();
        assert_eq!(off_for(&mut ctx, &crates[0]).unwrap(), None, "{mode}");
    }
}

/// A publish-only run records, in `attestation-outputs.json`, the digest of
/// each output it wrote and that it removed each output it removed; a later
/// run replaces the entries of the outputs it handles and keeps the rest. A
/// dry run and a run that is no publish-only run write no record.
#[test]
fn a_publish_only_run_records_each_output_it_wrote_or_removed_in_every_config_mode() {
    use anodizer_core::test_helpers::tag_families::SCOPE_MODES;

    let sha256 = |path: &Path| {
        format!(
            "sha256:{}",
            anodizer_core::hashing::sha256_file(path).unwrap()
        )
    };
    for mode in SCOPE_MODES {
        let (_repo, mut ctx, _crates) = publish_leg(mode, None);
        let dist = ctx.config.dist.clone();
        let record_path = AttestationOutputRecord::path(&dist);

        ctx.options.publish_only = false;
        AttestStage.run(&mut ctx).unwrap();
        assert!(!record_path.exists(), "{mode}: a build writes no record");

        ctx.options.publish_only = true;
        ctx.options.dry_run = true;
        AttestStage.run(&mut ctx).unwrap();
        assert!(!record_path.exists(), "{mode}: a dry run writes no record");
        ctx.options.dry_run = false;

        // Every output is written in full and recorded with its digest.
        AttestStage.run(&mut ctx).unwrap();
        let full = AttestationOutputRecord::read(&dist).unwrap().unwrap();
        let outputs: Vec<PathBuf> = ctx
            .artifacts
            .all()
            .iter()
            .filter(|a| is_attestation_output(a))
            .map(|a| a.path.clone())
            .collect();
        assert!(!outputs.is_empty(), "{mode}");
        assert_eq!(full.version, 1, "{mode}");
        assert_eq!(full.outputs.len(), outputs.len(), "{mode}: {full:?}");
        for path in &outputs {
            let relative = anodizer_core::dist::dist_relative(path, &dist);
            assert_eq!(
                full.output(&relative).unwrap().sha256,
                Some(sha256(path)),
                "{mode}: {relative}"
            );
        }

        // A leg that uploads no package, over crates whose only subjects are
        // packages, removes each output and records it as removed.
        drop(ctx.artifacts.set_aside(|a| a.kind == ArtifactKind::Archive));
        ctx.package_sign.no_consumer = true;
        AttestStage.run(&mut ctx).unwrap();
        let removed = AttestationOutputRecord::read(&dist).unwrap().unwrap();
        for path in &outputs {
            assert!(!path.exists(), "{mode}: {} is removed", path.display());
            let relative = anodizer_core::dist::dist_relative(path, &dist);
            assert_eq!(
                removed.output(&relative),
                Some(&RecordedOutput {
                    path: relative.clone(),
                    sha256: None
                }),
                "{mode}"
            );
        }
        let text = fs::read_to_string(&record_path).unwrap();
        assert!(
            text.ends_with("\n") && !text.contains("sha256"),
            "{mode}: a removed output carries no digest: {text}"
        );
    }
}

/// A dist with no record reads as none, and a file under the record's name
/// that is no record is refused naming it.
#[test]
fn a_file_that_is_no_attestation_record_is_refused_naming_it() {
    let tmp = tempfile::tempdir().unwrap();
    assert!(AttestationOutputRecord::read(tmp.path()).unwrap().is_none());
    fs::write(AttestationOutputRecord::path(tmp.path()), b"[]\n").unwrap();
    let err = format!(
        "{:#}",
        AttestationOutputRecord::read(tmp.path()).unwrap_err()
    );
    assert!(
        err.contains("attestation-outputs.json is not a record of attestation outputs"),
        "{err}"
    );
}
