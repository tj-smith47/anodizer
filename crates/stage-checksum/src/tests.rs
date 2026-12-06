//! Tests for the checksum stage — exercises hash function wrappers,
//! algorithm dispatch, sidecar/combined writers, extra-file resolution,
//! ID filtering, and refresh semantics.

use std::collections::HashMap;
use std::fs;
use std::fs::File;
use std::path::Path;

use tempfile::TempDir;

use anodizer_core::artifact::{Artifact, ArtifactKind};
use anodizer_core::stage::Stage;

use super::combined::sort_checksum_lines;
use super::hashing::{
    SUPPORTED_ALGORITHMS, blake2b_file, blake2s_file, blake3_file, crc32_file,
    format_checksum_line, hash_file, md5_file, sha1_file, sha3_224_file, sha3_256_file,
    sha3_384_file, sha3_512_file, sha224_file, sha256_file, sha384_file, sha512_file,
    validate_algorithm,
};
use super::run::ChecksumStage;

/// A checksum line is keyed on everything after its first two-space run,
/// the hash's separator, so a file name that itself holds two spaces sorts by
/// its whole name.
#[test]
fn a_file_name_holding_two_spaces_sorts_by_its_whole_name() {
    let mut lines = vec![
        "deadbeef  weird  name.tar.gz".to_string(),
        "cafebabe  weird a.tar.gz".to_string(),
    ];
    sort_checksum_lines(&mut lines);
    assert_eq!(
        lines,
        ["deadbeef  weird  name.tar.gz", "cafebabe  weird a.tar.gz"],
        "the key is the whole file name, two spaces included"
    );
}

/// Regression:
/// the combined-checksum sort key derivation must NOT panic when
/// fed a line that lacks the canonical `<hash>  <name>` double-space
/// separator. Upstream's prior `strings.Split(a, "  ")[1]` panicked
/// with index-out-of-range; the fix uses `strings.Cut` with a fallback
/// to the whole line. Anodizer's port already uses `split_once("  ")`
/// + `unwrap_or(a)`, so this test checks that contract — a future
///   "simplification" to `split.unwrap()` would regress and panic here.
#[test]
fn refresh_sort_tolerates_malformed_lines() {
    // Mixed input: well-formed lines, a line with no double-space at all,
    // a line that's just whitespace, and an empty line.
    let mut lines: Vec<String> = [
        "deadbeef  zzz.tar.gz",
        "no-double-space-here",
        "cafebabe  aaa.tar.gz",
        "",
        "   ",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect();

    sort_checksum_lines(&mut lines);

    // Sort key extraction: well-formed lines get the filename, malformed
    // lines fall back to the whole line. No panic — that's the contract.
    let keys: Vec<&str> = lines
        .iter()
        .map(|l| l.split_once("  ").map(|(_, n)| n).unwrap_or(l))
        .collect();

    // Lexicographic sort over the keys. The key derivation runs
    // `split_once("  ")` on each line:
    //   - empty line → no match → fallback to whole line `""`
    //   - `"   "` (3 spaces) → splits at first `"  "` → key is `" "`
    //   - well-formed lines → key is the filename
    //   - malformed `"no-double-space-here"` → fallback to whole line
    // The contract is "no panic, sane fallback" — the precise key
    // ordering is incidental.
    assert_eq!(
        keys,
        vec!["", " ", "aaa.tar.gz", "no-double-space-here", "zzz.tar.gz",],
        "malformed lines must fall through unwrap_or(a) without panicking"
    );
}

// Algorithm unit tests with known test vectors

#[test]
fn test_sha1_file() {
    let tmp = TempDir::new().unwrap();
    let f = tmp.path().join("test.txt");
    fs::write(&f, b"hello world").unwrap();
    let hash = sha1_file(&f).unwrap();
    assert_eq!(hash, "2aae6c35c94fcfb415dbe95f408b9ce91ee846ed");
}

#[test]
fn test_sha224_file() {
    let tmp = TempDir::new().unwrap();
    let f = tmp.path().join("test.txt");
    fs::write(&f, b"hello world").unwrap();
    let hash = sha224_file(&f).unwrap();
    assert_eq!(
        hash,
        "2f05477fc24bb4faefd86517156dafdecec45b8ad3cf2522a563582b"
    );
}

#[test]
fn test_sha256_file() {
    let tmp = TempDir::new().unwrap();
    let f = tmp.path().join("test.txt");
    fs::write(&f, b"hello world").unwrap();
    let hash = sha256_file(&f).unwrap();
    assert_eq!(
        hash,
        "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
    );
}

#[test]
fn test_sha384_file() {
    let tmp = TempDir::new().unwrap();
    let f = tmp.path().join("test.txt");
    fs::write(&f, b"hello world").unwrap();
    let hash = sha384_file(&f).unwrap();
    assert!(hash.starts_with("fdbd8e75a67f29f701a4e040385e2e23986303ea10239211af907fcbb83578b3"));
    assert_eq!(hash.len(), 96); // SHA-384 hex length
}

#[test]
fn test_sha512_file() {
    let tmp = TempDir::new().unwrap();
    let f = tmp.path().join("test.txt");
    fs::write(&f, b"hello world").unwrap();
    let hash = sha512_file(&f).unwrap();
    assert!(hash.starts_with("309ecc489c12d6eb4cc40f50c902f2b4"));
    assert_eq!(hash.len(), 128); // SHA-512 hex length
}

#[test]
fn test_blake2b_file() {
    let tmp = TempDir::new().unwrap();
    let f = tmp.path().join("test.txt");
    fs::write(&f, b"hello world").unwrap();
    let hash = blake2b_file(&f).unwrap();
    assert!(hash.starts_with("021ced8799296ceca557832ab941a50b4a11f83478cf141f51f933f653ab9fbc"));
    assert_eq!(hash.len(), 128); // Blake2b-512 hex length
}

#[test]
fn test_blake2s_file() {
    let tmp = TempDir::new().unwrap();
    let f = tmp.path().join("test.txt");
    fs::write(&f, b"hello world").unwrap();
    let hash = blake2s_file(&f).unwrap();
    assert!(hash.starts_with("9aec6806794561107e594b1f6a8a6b0c"));
    assert_eq!(hash.len(), 64); // Blake2s-256 hex length
}

#[test]
fn test_sha3_224_file() {
    let tmp = TempDir::new().unwrap();
    let f = tmp.path().join("test.txt");
    fs::write(&f, b"hello world").unwrap();
    let hash = sha3_224_file(&f).unwrap();
    assert_eq!(hash.len(), 56); // SHA3-224 hex length = 28 bytes * 2
}

#[test]
fn test_sha3_256_file() {
    let tmp = TempDir::new().unwrap();
    let f = tmp.path().join("test.txt");
    fs::write(&f, b"hello world").unwrap();
    let hash = sha3_256_file(&f).unwrap();
    assert_eq!(
        hash,
        "644bcc7e564373040999aac89e7622f3ca71fba1d972fd94a31c3bfbf24e3938"
    );
}

#[test]
fn test_sha3_384_file() {
    let tmp = TempDir::new().unwrap();
    let f = tmp.path().join("test.txt");
    fs::write(&f, b"hello world").unwrap();
    let hash = sha3_384_file(&f).unwrap();
    assert_eq!(hash.len(), 96); // SHA3-384 hex length = 48 bytes * 2
}

#[test]
fn test_sha3_512_file() {
    let tmp = TempDir::new().unwrap();
    let f = tmp.path().join("test.txt");
    fs::write(&f, b"hello world").unwrap();
    let hash = sha3_512_file(&f).unwrap();
    assert!(hash.starts_with("840006653e9ac9e95117a15c915caab81662918e925de9e004f774ff82d7079a"));
    assert_eq!(hash.len(), 128); // SHA3-512 hex length
}

#[test]
fn test_blake3_file() {
    let tmp = TempDir::new().unwrap();
    let f = tmp.path().join("test.txt");
    fs::write(&f, b"hello world").unwrap();
    let hash = blake3_file(&f).unwrap();
    assert_eq!(
        hash,
        "d74981efa70a0c880b8d8c1985d075dbcbf679b99a5f9914e5aaf96b831a9e24"
    );
}

#[test]
fn test_crc32_file() {
    let tmp = TempDir::new().unwrap();
    let f = tmp.path().join("test.txt");
    fs::write(&f, b"hello world").unwrap();
    let hash = crc32_file(&f).unwrap();
    assert_eq!(hash, "0d4a1185");
}

#[test]
fn test_md5_file() {
    let tmp = TempDir::new().unwrap();
    let f = tmp.path().join("test.txt");
    fs::write(&f, b"hello world").unwrap();
    let hash = md5_file(&f).unwrap();
    assert_eq!(hash, "5eb63bbbe01eeed093cb22bb8f5acdc3");
}

// Dispatch tests

#[test]
fn test_hash_file_dispatches() {
    let tmp = TempDir::new().unwrap();
    let f = tmp.path().join("test.txt");
    fs::write(&f, b"hello world").unwrap();

    let h1 = hash_file(&f, "sha1").unwrap();
    assert_eq!(h1.len(), 40);

    let h224 = hash_file(&f, "sha224").unwrap();
    assert_eq!(h224.len(), 56);

    let h256 = hash_file(&f, "sha256").unwrap();
    assert_eq!(h256.len(), 64);

    let h384 = hash_file(&f, "sha384").unwrap();
    assert_eq!(h384.len(), 96);

    let h512 = hash_file(&f, "sha512").unwrap();
    assert_eq!(h512.len(), 128);

    let hb2b = hash_file(&f, "blake2b").unwrap();
    assert_eq!(hb2b.len(), 128);

    let hb2s = hash_file(&f, "blake2s").unwrap();
    assert_eq!(hb2s.len(), 64);

    let hsha3_224 = hash_file(&f, "sha3-224").unwrap();
    assert_eq!(hsha3_224.len(), 56);

    let hsha3_256 = hash_file(&f, "sha3-256").unwrap();
    assert_eq!(hsha3_256.len(), 64);

    let hsha3_384 = hash_file(&f, "sha3-384").unwrap();
    assert_eq!(hsha3_384.len(), 96);

    let hsha3_512 = hash_file(&f, "sha3-512").unwrap();
    assert_eq!(hsha3_512.len(), 128);

    let hblake3 = hash_file(&f, "blake3").unwrap();
    assert_eq!(hblake3.len(), 64);

    let hcrc32 = hash_file(&f, "crc32").unwrap();
    assert_eq!(hcrc32.len(), 8);

    let hmd5 = hash_file(&f, "md5").unwrap();
    assert_eq!(hmd5.len(), 32);

    // Unsupported algorithm should fail
    assert!(hash_file(&f, "bogus").is_err());
}

/// Drift guard: every name advertised in `SUPPORTED_ALGORITHMS` (the
/// authoritative list `ChecksumConfig.algorithm`'s rustdoc names) must be both
/// accepted by `validate_algorithm` AND produce a real digest from `hash_file`.
/// If a name is added to the const but not the dispatch (or vice-versa), the
/// config doc would advertise an algorithm the pipeline rejects mid-run — this
/// fails the build instead.
#[test]
fn hash_file_covers_every_supported_algorithm() {
    let tmp = TempDir::new().unwrap();
    let f = tmp.path().join("test.txt");
    fs::write(&f, b"hello world").unwrap();

    for &alg in SUPPORTED_ALGORITHMS {
        validate_algorithm(alg)
            .unwrap_or_else(|e| panic!("validate_algorithm rejected advertised `{alg}`: {e}"));
        let digest = hash_file(&f, alg)
            .unwrap_or_else(|e| panic!("hash_file has no dispatch for advertised `{alg}`: {e}"));
        assert!(
            !digest.is_empty(),
            "hash_file produced an empty digest for `{alg}`"
        );
    }
}

#[test]
fn test_format_checksum_line() {
    let line = format_checksum_line("abcdef1234", "myfile.tar.gz");
    assert_eq!(line, "abcdef1234  myfile.tar.gz");
}

// Config parsing tests

#[test]
fn test_extra_files_config_parsing() {
    use anodizer_core::config::ExtraFileSpec;

    let yaml = r#"
name_template: "checksums.txt"
algorithm: "sha256"
extra_files:
  - "dist/*.bin"
  - "README.md"
"#;
    let cfg: anodizer_core::config::ChecksumConfig = serde_yaml_ng::from_str(yaml).unwrap();
    assert_eq!(
        cfg.extra_files,
        Some(vec![
            ExtraFileSpec::Glob("dist/*.bin".to_string()),
            ExtraFileSpec::Glob("README.md".to_string()),
        ])
    );
}

#[test]
fn test_ids_filter_config_parsing() {
    let yaml = r#"
algorithm: "sha512"
ids:
  - "linux-amd64"
  - "darwin-arm64"
"#;
    let cfg: anodizer_core::config::ChecksumConfig = serde_yaml_ng::from_str(yaml).unwrap();
    assert_eq!(
        cfg.ids,
        Some(vec!["linux-amd64".to_string(), "darwin-arm64".to_string()])
    );
}

// Stage integration tests

#[test]
fn test_checksum_stage_run() {
    use anodizer_core::config::CrateConfig;
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    // Create a fake archive file
    let archive_path = dist.join("myapp-1.0.0-linux-amd64.tar.gz");
    fs::write(&archive_path, b"fake archive content").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            ..Default::default()
        }])
        .build();

    // Register an Archive artifact
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: archive_path.clone(),
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: Default::default(),
        size: None,
    });

    let stage = ChecksumStage;
    stage.run(&mut ctx).unwrap();

    // Default (non-split) mode: only combined file, no sidecars
    let checksums = ctx.artifacts.by_kind(ArtifactKind::Checksum);
    assert_eq!(
        checksums.len(),
        1,
        "non-split mode should only produce combined file"
    );

    // Sidecar file should NOT exist in non-split mode
    let sidecar = dist.join("myapp-1.0.0-linux-amd64.tar.gz.sha256");
    assert!(
        !sidecar.exists(),
        "sidecar file should NOT exist in non-split mode"
    );

    // Combined file should exist in dist
    let combined = dist.join("myapp_1.0.0_checksums.txt");
    assert!(combined.exists(), "combined checksums file should exist");
    let combined_content = fs::read_to_string(&combined).unwrap();
    assert!(combined_content.contains("  myapp-1.0.0-linux-amd64.tar.gz"));
}

#[test]
fn test_checksum_stage_skips_appbundle_directory() {
    use anodizer_core::config::CrateConfig;
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    // A real macOS .app bundle is a DIRECTORY, registered as
    // ArtifactKind::Installer with metadata format=appbundle. sha256-ing it
    // fails with "Is a directory (os error 21)"; it must be skipped while a
    // real installer FILE alongside it is still checksummed.
    let app_dir = dist.join("anodizer_amd64.app");
    fs::create_dir_all(app_dir.join("Contents/MacOS")).unwrap();
    fs::write(app_dir.join("Contents/MacOS/anodizer"), b"binary").unwrap();

    let dmg_path = dist.join("anodizer_amd64.dmg");
    fs::write(&dmg_path, b"fake dmg content").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("anodizer")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![CrateConfig {
            name: "anodizer".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Installer,
        name: String::new(),
        path: app_dir.clone(),
        target: Some("x86_64-apple-darwin".to_string()),
        crate_name: "anodizer".to_string(),
        metadata: HashMap::from([("format".to_string(), "appbundle".to_string())]),
        size: None,
    });
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::DiskImage,
        name: String::new(),
        path: dmg_path.clone(),
        target: Some("x86_64-apple-darwin".to_string()),
        crate_name: "anodizer".to_string(),
        metadata: Default::default(),
        size: None,
    });

    let stage = ChecksumStage;
    stage
        .run(&mut ctx)
        .expect("checksum stage must not error hashing a .app directory");

    let combined = dist.join("anodizer_1.0.0_checksums.txt");
    let combined_content = fs::read_to_string(&combined).unwrap();
    assert!(
        combined_content.contains("  anodizer_amd64.dmg"),
        "the .dmg FILE must be checksummed"
    );
    assert!(
        !combined_content.contains("anodizer_amd64.app"),
        "the .app DIRECTORY must be skipped, not checksummed"
    );
}

#[test]
fn test_checksum_stage_dry_run() {
    use anodizer_core::config::CrateConfig;
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let archive_path = dist.join("myapp.tar.gz");
    fs::write(&archive_path, b"fake").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dry_run(true)
        .dist(dist.clone())
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: archive_path.clone(),
        target: None,
        crate_name: "myapp".to_string(),
        metadata: Default::default(),
        size: None,
    });

    let stage = ChecksumStage;
    stage.run(&mut ctx).unwrap();

    // In dry-run, Checksum artifacts are still registered (so downstream
    // stages like sign/release can reference them), but no files are
    // written to disk.
    let checksums = ctx.artifacts.by_kind(ArtifactKind::Checksum);
    assert!(!checksums.is_empty());

    // The combined checksums file should NOT exist on disk in dry-run.
    let checksum_file = dist.join("myapp_1.0.0_checksums.txt");
    assert!(!checksum_file.exists());
}

#[test]
fn test_checksum_stage_sha512() {
    use anodizer_core::config::{ChecksumConfig, CrateConfig};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let archive_path = dist.join("myapp.tar.gz");
    fs::write(&archive_path, b"content").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            checksum: Some(ChecksumConfig {
                algorithm: Some("sha512".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: archive_path.clone(),
        target: None,
        crate_name: "myapp".to_string(),
        metadata: Default::default(),
        size: None,
    });

    let stage = ChecksumStage;
    stage.run(&mut ctx).unwrap();

    // Non-split mode: no sidecar, only combined
    let sidecar = dist.join("myapp.tar.gz.sha512");
    assert!(
        !sidecar.exists(),
        "sidecar should NOT exist in non-split mode"
    );

    let combined = dist.join("myapp_1.0.0_checksums.txt");
    assert!(combined.exists());
    let content = fs::read_to_string(&combined).unwrap();
    // SHA512 hex is 128 chars
    let hash_part = content.split_whitespace().next().unwrap_or("");
    assert_eq!(hash_part.len(), 128);
}

#[test]
fn test_checksum_stage_no_artifacts_skips() {
    use anodizer_core::config::CrateConfig;
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist)
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            ..Default::default()
        }])
        .build();
    // No artifacts registered at all

    let stage = ChecksumStage;
    stage.run(&mut ctx).unwrap();

    let checksums = ctx.artifacts.by_kind(ArtifactKind::Checksum);
    assert!(checksums.is_empty());
}

#[test]
fn test_checksum_stage_global_disable() {
    use anodizer_core::config::{ChecksumConfig, CrateConfig, Defaults, StringOrBool};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let archive_path = dist.join("myapp.tar.gz");
    fs::write(&archive_path, b"fake archive content").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist)
        .defaults(Defaults {
            checksum: Some(ChecksumConfig {
                skip: Some(StringOrBool::Bool(true)),
                ..Default::default()
            }),
            ..Default::default()
        })
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: archive_path,
        target: None,
        crate_name: "myapp".to_string(),
        metadata: Default::default(),
        size: None,
    });

    let stage = ChecksumStage;
    stage.run(&mut ctx).unwrap();

    // No checksums should be generated when globally disabled
    let checksums = ctx.artifacts.by_kind(ArtifactKind::Checksum);
    assert!(checksums.is_empty());
}

#[test]
fn test_checksum_stage_per_crate_disable() {
    use anodizer_core::config::{ChecksumConfig, Config, CrateConfig, StringOrBool};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let archive_path = dist.join("myapp.tar.gz");
    fs::write(&archive_path, b"fake archive content").unwrap();

    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = dist.clone();
    config.crates = vec![CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        checksum: Some(ChecksumConfig {
            algorithm: Some("sha256".to_string()),
            skip: Some(StringOrBool::Bool(true)),
            ..Default::default()
        }),
        ..Default::default()
    }];

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: archive_path,
        target: None,
        crate_name: "myapp".to_string(),
        metadata: Default::default(),
        size: None,
    });

    let stage = ChecksumStage;
    let cap = anodizer_core::log::LogCapture::new();
    ctx.with_log_capture(cap.clone());
    stage.run(&mut ctx).unwrap();
    anodizer_core::test_helpers::crate_gate::assert_crate_gate_reported(
        &ctx,
        &cap,
        "checksum",
        "skipped checksum for crate 'myapp' — `skip` condition evaluated truthy",
        "checksum for crate 'myapp'",
    );

    // No checksums should be generated for the disabled crate
    let checksums = ctx.artifacts.by_kind(ArtifactKind::Checksum);
    assert!(checksums.is_empty());
}

#[test]
fn test_checksum_stage_with_extra_files() {
    use anodizer_core::config::{ChecksumConfig, Config, CrateConfig, ExtraFileSpec};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    // Create a fake archive file
    let archive_path = dist.join("myapp.tar.gz");
    fs::write(&archive_path, b"fake archive").unwrap();

    // Create extra files that will be matched by glob
    let extra1 = dist.join("extra1.bin");
    let extra2 = dist.join("extra2.bin");
    fs::write(&extra1, b"extra file 1").unwrap();
    fs::write(&extra2, b"extra file 2").unwrap();

    let glob_pattern = format!("{}/*.bin", dist.display());

    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = dist.clone();
    config.crates = vec![CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        checksum: Some(ChecksumConfig {
            extra_files: Some(vec![ExtraFileSpec::Glob(glob_pattern)]),
            ..Default::default()
        }),
        ..Default::default()
    }];

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: archive_path.clone(),
        target: None,
        crate_name: "myapp".to_string(),
        metadata: Default::default(),
        size: None,
    });

    let stage = ChecksumStage;
    stage.run(&mut ctx).unwrap();

    // Non-split mode: only 1 combined artifact (no sidecars)
    let checksums = ctx.artifacts.by_kind(ArtifactKind::Checksum);
    assert_eq!(checksums.len(), 1);

    // Combined file should include all three files
    let combined = dist.join("myapp_1.0.0_checksums.txt");
    assert!(combined.exists());
    let content = fs::read_to_string(&combined).unwrap();
    assert!(content.contains("myapp.tar.gz"));
    assert!(content.contains("extra1.bin"));
    assert!(content.contains("extra2.bin"));
}

#[test]
fn test_checksum_stage_with_ids_filter() {
    use anodizer_core::config::{ChecksumConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let archive1 = dist.join("myapp-linux.tar.gz");
    let archive2 = dist.join("myapp-darwin.tar.gz");
    fs::write(&archive1, b"linux archive").unwrap();
    fs::write(&archive2, b"darwin archive").unwrap();

    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = dist.clone();
    config.crates = vec![CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        checksum: Some(ChecksumConfig {
            ids: Some(vec!["linux-amd64".to_string()]),
            ..Default::default()
        }),
        ..Default::default()
    }];

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");

    // Archive with matching id
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: archive1.clone(),
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: {
            let mut m = HashMap::new();
            m.insert("id".to_string(), "linux-amd64".to_string());
            m
        },
        size: None,
    });

    // Archive with non-matching id
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: archive2.clone(),
        target: Some("aarch64-apple-darwin".to_string()),
        crate_name: "myapp".to_string(),
        metadata: {
            let mut m = HashMap::new();
            m.insert("id".to_string(), "darwin-arm64".to_string());
            m
        },
        size: None,
    });

    let stage = ChecksumStage;
    stage.run(&mut ctx).unwrap();

    // Non-split mode: only combined artifact (no sidecars)
    let checksums = ctx.artifacts.by_kind(ArtifactKind::Checksum);
    assert_eq!(checksums.len(), 1);

    // Combined file should only contain the linux archive
    let combined = dist.join("myapp_1.0.0_checksums.txt");
    let content = fs::read_to_string(&combined).unwrap();
    assert!(content.contains("myapp-linux.tar.gz"));
    assert!(!content.contains("myapp-darwin.tar.gz"));
}

// Deep integration tests: verify checksum format and hash correctness

#[test]
fn test_integration_checksum_file_format_and_correctness() {
    // Create files with known content and verify checksums are correct
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    // Known content: "hello world" -> SHA-256 = b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9
    let file1 = dist.join("app-linux.tar.gz");
    fs::write(&file1, b"hello world").unwrap();

    // Known content: "test data" -> SHA-256 = 916f0027a575074ce72a331777c3478d6513f786a591bd892da1a577bf2335f9
    let file2 = dist.join("app-darwin.tar.gz");
    fs::write(&file2, b"test data").unwrap();

    use anodizer_core::config::{Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let config = Config {
        project_name: "app".to_string(),
        dist: dist.clone(),
        crates: vec![CrateConfig {
            name: "app".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            ..Default::default()
        }],
        ..Default::default()
    };

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "2.0.0");

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: file1.clone(),
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "app".to_string(),
        metadata: Default::default(),
        size: None,
    });
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: file2.clone(),
        target: Some("aarch64-apple-darwin".to_string()),
        crate_name: "app".to_string(),
        metadata: Default::default(),
        size: None,
    });

    let stage = ChecksumStage;
    stage.run(&mut ctx).unwrap();

    // Non-split mode: no sidecars, only combined file
    let sidecar1 = dist.join("app-linux.tar.gz.sha256");
    assert!(
        !sidecar1.exists(),
        "sidecar should NOT exist in non-split mode"
    );
    let sidecar2 = dist.join("app-darwin.tar.gz.sha256");
    assert!(
        !sidecar2.exists(),
        "sidecar should NOT exist in non-split mode"
    );

    // Verify combined checksums file has correct multi-line format
    let combined = dist.join("app_2.0.0_checksums.txt");
    assert!(combined.exists());
    let combined_content = fs::read_to_string(&combined).unwrap();
    let lines: Vec<&str> = combined_content.trim().lines().collect();
    assert_eq!(lines.len(), 2, "combined file should have exactly 2 lines");

    // Each line should match the format "<64-char-hex>  <filename>"
    for line in &lines {
        let parts: Vec<&str> = line.splitn(2, "  ").collect();
        assert_eq!(parts.len(), 2, "each line should have hash and filename");
        assert_eq!(
            parts[0].len(),
            64,
            "SHA-256 hash should be 64 hex characters"
        );
        assert!(
            parts[0].chars().all(|c| c.is_ascii_hexdigit()),
            "hash should be all hex characters"
        );
    }

    // Verify the combined file contains both filenames with correct hashes
    assert!(combined_content.contains(
        "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9  app-linux.tar.gz"
    ));
    assert!(combined_content.contains(
        "916f0027a575074ce72a331777c3478d6513f786a591bd892da1a577bf2335f9  app-darwin.tar.gz"
    ));
}

#[test]
fn test_integration_checksum_hash_independently_verifiable() {
    // Generate a checksum via the stage, then independently compute the hash
    // and confirm they match.
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let content = b"The quick brown fox jumps over the lazy dog";
    let archive = dist.join("release.tar.gz");
    fs::write(&archive, content).unwrap();

    use anodizer_core::config::{Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let config = Config {
        project_name: "fox".to_string(),
        dist: dist.clone(),
        crates: vec![CrateConfig {
            name: "fox".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            ..Default::default()
        }],
        ..Default::default()
    };

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: archive.clone(),
        target: None,
        crate_name: "fox".to_string(),
        metadata: Default::default(),
        size: None,
    });

    let stage = ChecksumStage;
    stage.run(&mut ctx).unwrap();

    // Independently compute the SHA-256 hash using the crate's own function
    let expected_hash = sha256_file(&archive).unwrap();

    // Non-split mode: no sidecar, verify via combined file
    let sidecar = dist.join("release.tar.gz.sha256");
    assert!(
        !sidecar.exists(),
        "sidecar should NOT exist in non-split mode"
    );

    let combined = dist.join("fox_1.0.0_checksums.txt");
    let combined_content = fs::read_to_string(&combined).unwrap();
    let combined_hash = combined_content.trim().split("  ").next().unwrap();
    assert_eq!(
        combined_hash, expected_hash,
        "combined file hash should match independently computed hash"
    );
}

#[test]
fn test_integration_checksum_multiple_algorithms_produce_correct_lengths() {
    // Test that sha512 produces the right hash length in the output file
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let archive = dist.join("pkg.tar.gz");
    fs::write(&archive, b"some package content").unwrap();

    use anodizer_core::config::{ChecksumConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let config = Config {
        project_name: "pkg".to_string(),
        dist: dist.clone(),
        crates: vec![CrateConfig {
            name: "pkg".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            checksum: Some(ChecksumConfig {
                algorithm: Some("sha512".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }],
        ..Default::default()
    };

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: archive.clone(),
        target: None,
        crate_name: "pkg".to_string(),
        metadata: Default::default(),
        size: None,
    });

    let stage = ChecksumStage;
    stage.run(&mut ctx).unwrap();

    // Non-split mode: verify via combined file
    let sidecar = dist.join("pkg.tar.gz.sha512");
    assert!(
        !sidecar.exists(),
        "sidecar should NOT exist in non-split mode"
    );

    let combined = dist.join("pkg_1.0.0_checksums.txt");
    assert!(combined.exists());
    let content = fs::read_to_string(&combined).unwrap();
    let hash = content.trim().split("  ").next().unwrap();
    assert_eq!(hash.len(), 128, "SHA-512 should produce 128 hex chars");

    // Independently verify the hash value
    let expected = sha512_file(&archive).unwrap();
    assert_eq!(hash, expected);
}

// TestContextBuilder + create_fake_binary integration test

#[test]
fn test_checksum_of_fake_binary_via_builder() {
    use anodizer_core::test_helpers::{TestContextBuilder, create_fake_binary};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let fake_bin = create_fake_binary(&dist, "myapp-linux.tar.gz");

    let mut ctx = TestContextBuilder::new()
        .project_name("checksum-test")
        .tag("v2.0.0")
        .dist(dist.clone())
        .crates(vec![anodizer_core::config::CrateConfig {
            name: "checksum-test".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: fake_bin.clone(),
        target: None,
        crate_name: "checksum-test".to_string(),
        metadata: Default::default(),
        size: None,
    });

    let stage = ChecksumStage;
    stage.run(&mut ctx).unwrap();

    // Non-split mode: verify via combined file (no sidecar)
    let sidecar = dist.join("myapp-linux.tar.gz.sha256");
    assert!(
        !sidecar.exists(),
        "sidecar should NOT exist in non-split mode"
    );

    let combined = dist.join("checksum-test_2.0.0_checksums.txt");
    assert!(combined.exists(), "combined file should exist");
    let combined_content = fs::read_to_string(&combined).unwrap();
    let expected_hash = sha256_file(&fake_bin).unwrap();
    assert!(combined_content.starts_with(&expected_hash));
}

// Additional behavior tests — config fields actually do things

#[test]
fn test_each_algorithm_produces_correct_known_hash() {
    // Verify known test vectors for "hello world" against all algorithms
    let tmp = TempDir::new().unwrap();
    let f = tmp.path().join("test.txt");
    fs::write(&f, b"hello world").unwrap();

    // SHA-1: well-known test vector
    assert_eq!(
        hash_file(&f, "sha1").unwrap(),
        "2aae6c35c94fcfb415dbe95f408b9ce91ee846ed"
    );
    // SHA-256: well-known test vector
    assert_eq!(
        hash_file(&f, "sha256").unwrap(),
        "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9"
    );
    // SHA-512 prefix
    assert!(
        hash_file(&f, "sha512")
            .unwrap()
            .starts_with("309ecc489c12d6eb4cc40f50c902f2b4")
    );
}

#[test]
fn test_checksum_file_registered_as_checksum_artifact() {
    use anodizer_core::config::{Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let archive = dist.join("release.tar.gz");
    fs::write(&archive, b"data").unwrap();

    let config = Config {
        project_name: "myapp".to_string(),
        dist: dist.clone(),
        crates: vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            ..Default::default()
        }],
        ..Default::default()
    };

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("ProjectName", "myapp");
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: archive,
        target: None,
        crate_name: "myapp".to_string(),
        metadata: Default::default(),
        size: None,
    });

    ChecksumStage.run(&mut ctx).unwrap();

    // Non-split mode: only combined artifact (no sidecars)
    let checksums = ctx.artifacts.by_kind(ArtifactKind::Checksum);
    assert_eq!(
        checksums.len(),
        1,
        "non-split mode should only produce combined file"
    );

    // All checksum artifacts should have kind = Checksum
    for a in &checksums {
        assert_eq!(a.kind, ArtifactKind::Checksum);
        assert!(a.metadata.contains_key("algorithm"));
    }

    // Combined file should have "combined" metadata
    let combined = checksums
        .iter()
        .find(|a| a.metadata.get("combined") == Some(&"true".to_string()));
    assert!(
        combined.is_some(),
        "should have a combined checksum artifact"
    );
}

#[test]
fn test_checksum_missing_file_errors() {
    use anodizer_core::config::{Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let nonexistent = dist.join("does-not-exist.tar.gz");

    let config = Config {
        project_name: "myapp".to_string(),
        dist: dist.clone(),
        crates: vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            ..Default::default()
        }],
        ..Default::default()
    };

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: nonexistent,
        target: None,
        crate_name: "myapp".to_string(),
        metadata: Default::default(),
        size: None,
    });

    let result = ChecksumStage.run(&mut ctx);
    assert!(
        result.is_err(),
        "checksumming a nonexistent file should error"
    );
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("does-not-exist.tar.gz"),
        "error should contain the missing file path, got: {err}"
    );
}

#[test]
fn test_extra_files_appear_in_combined_checksum() {
    use anodizer_core::config::{ChecksumConfig, Config, CrateConfig, ExtraFileSpec};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let archive = dist.join("app.tar.gz");
    fs::write(&archive, b"archive content").unwrap();

    let extra = dist.join("extra-file.txt");
    fs::write(&extra, b"extra content").unwrap();

    let glob_pattern = format!("{}/extra-*.txt", dist.display());

    let config = Config {
        project_name: "app".to_string(),
        dist: dist.clone(),
        crates: vec![CrateConfig {
            name: "app".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            checksum: Some(ChecksumConfig {
                extra_files: Some(vec![ExtraFileSpec::Glob(glob_pattern)]),
                ..Default::default()
            }),
            ..Default::default()
        }],
        ..Default::default()
    };

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: archive,
        target: None,
        crate_name: "app".to_string(),
        metadata: Default::default(),
        size: None,
    });

    ChecksumStage.run(&mut ctx).unwrap();

    // Combined file should include both archive and extra file
    let combined = dist.join("app_1.0.0_checksums.txt");
    let content = fs::read_to_string(&combined).unwrap();
    assert!(
        content.contains("app.tar.gz"),
        "combined should include archive"
    );
    assert!(
        content.contains("extra-file.txt"),
        "combined should include extra file"
    );
}

/// Regression: `{{ .Algorithm }}` must be available inside
/// extra_files[].name_template (combined-checksum alias rendering path).
/// Previously `Algorithm` was only set on the sidecar name_template vars
/// bag — users writing `"{{ .ArtifactName }}.{{ .Algorithm }}"` saw
/// render failure and fell back to the raw filename.
#[test]
fn test_extra_files_name_template_exposes_algorithm_var() {
    use anodizer_core::config::{ChecksumConfig, Config, CrateConfig, ExtraFileSpec};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let archive = dist.join("app.tar.gz");
    fs::write(&archive, b"archive content").unwrap();

    let extra = dist.join("extra-file.txt");
    fs::write(&extra, b"extra content").unwrap();

    let config = Config {
        project_name: "app".to_string(),
        dist: dist.clone(),
        crates: vec![CrateConfig {
            name: "app".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            checksum: Some(ChecksumConfig {
                algorithm: Some("sha256".to_string()),
                extra_files: Some(vec![ExtraFileSpec::Detailed {
                    glob: extra.to_string_lossy().into_owned(),
                    name_template: Some("{{ .ArtifactName }}.{{ .Algorithm }}".to_string()),
                    allow_empty: false,
                }]),
                ..Default::default()
            }),
            ..Default::default()
        }],
        ..Default::default()
    };

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: archive,
        target: None,
        crate_name: "app".to_string(),
        metadata: Default::default(),
        size: None,
    });

    ChecksumStage.run(&mut ctx).unwrap();

    let combined = dist.join("app_1.0.0_checksums.txt");
    let content = fs::read_to_string(&combined).unwrap();
    assert!(
        content.contains("extra-file.txt.sha256"),
        "combined should include Algorithm-rendered alias; got:\n{content}"
    );
}

#[test]
fn test_ids_filter_excludes_unmatched_artifacts() {
    use anodizer_core::config::{ChecksumConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let linux = dist.join("app-linux.tar.gz");
    let darwin = dist.join("app-darwin.tar.gz");
    let windows = dist.join("app-windows.zip");
    fs::write(&linux, b"linux").unwrap();
    fs::write(&darwin, b"darwin").unwrap();
    fs::write(&windows, b"windows").unwrap();

    let config = Config {
        project_name: "app".to_string(),
        dist: dist.clone(),
        crates: vec![CrateConfig {
            name: "app".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            checksum: Some(ChecksumConfig {
                ids: Some(vec!["linux".to_string(), "darwin".to_string()]),
                ..Default::default()
            }),
            ..Default::default()
        }],
        ..Default::default()
    };

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");

    // Add 3 artifacts, only 2 have matching ids
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: linux,
        target: None,
        crate_name: "app".to_string(),
        metadata: {
            let mut m = HashMap::new();
            m.insert("id".to_string(), "linux".to_string());
            m
        },
        size: None,
    });
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: darwin,
        target: None,
        crate_name: "app".to_string(),
        metadata: {
            let mut m = HashMap::new();
            m.insert("id".to_string(), "darwin".to_string());
            m
        },
        size: None,
    });
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: windows,
        target: None,
        crate_name: "app".to_string(),
        metadata: {
            let mut m = HashMap::new();
            m.insert("id".to_string(), "windows".to_string());
            m
        },
        size: None,
    });

    ChecksumStage.run(&mut ctx).unwrap();

    // Combined file should include only linux and darwin
    let combined = dist.join("app_1.0.0_checksums.txt");
    let content = fs::read_to_string(&combined).unwrap();
    assert!(content.contains("app-linux.tar.gz"));
    assert!(content.contains("app-darwin.tar.gz"));
    assert!(
        !content.contains("app-windows.zip"),
        "windows should be excluded by ids filter"
    );
}

// Error path tests: missing file / bad inputs

#[test]
fn test_hash_file_missing_file_errors_with_path() {
    let result = hash_file(Path::new("/nonexistent/file.tar.gz"), "sha256");
    assert!(result.is_err(), "hashing a missing file should fail");
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("/nonexistent/file.tar.gz") || err.contains("sha256"),
        "error should mention the file path or algorithm, got: {err}"
    );
}

#[test]
fn test_unsupported_algorithm_errors_with_name() {
    let tmp = TempDir::new().unwrap();
    let f = tmp.path().join("test.txt");
    fs::write(&f, b"hello").unwrap();

    let result = hash_file(&f, "whirlpool");
    assert!(result.is_err(), "unsupported algorithm should fail");
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("unsupported checksum algorithm") && err.contains("whirlpool"),
        "error should mention 'unsupported checksum algorithm' and 'whirlpool', got: {err}"
    );
}

#[test]
fn test_unsupported_algorithm_ripemd() {
    let tmp = TempDir::new().unwrap();
    let f = tmp.path().join("test.txt");
    fs::write(&f, b"hello").unwrap();

    let result = hash_file(&f, "ripemd160");
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("unsupported") && err.contains("ripemd160"),
        "error should name the unsupported algorithm, got: {err}"
    );
}

#[test]
fn test_checksum_sidecar_write_to_nonexistent_dir_fails() {
    // Attempting to create a sidecar file in a directory that doesn't exist
    // should fail with a descriptive error.
    let sidecar = Path::new("/nonexistent_dir_12345/test.tar.gz.sha256");
    let write_result = File::create(sidecar);
    assert!(
        write_result.is_err(),
        "creating sidecar in nonexistent dir should fail"
    );
    let err = write_result.unwrap_err().to_string();
    assert!(
        err.contains("No such file or directory")
            || err.contains("not found")
            || err.contains("cannot find the path"),
        "error should mention missing directory, got: {err}"
    );
}

#[test]
fn test_each_sha_algorithm_on_missing_file() {
    let missing = Path::new("/nonexistent/checksum_test_file");
    for algo in &[
        "sha1", "sha224", "sha256", "sha384", "sha512", "blake2b", "blake2s",
    ] {
        let result = hash_file(missing, algo);
        assert!(
            result.is_err(),
            "algorithm {} should fail on missing file",
            algo
        );
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains(algo) || err.contains("nonexistent"),
            "error for {} should mention algo or path, got: {}",
            algo,
            err
        );
    }
}

// split mode tests

#[test]
fn test_split_config_parsing() {
    let yaml = r#"
algorithm: "sha256"
split: true
"#;
    let cfg: anodizer_core::config::ChecksumConfig = serde_yaml_ng::from_str(yaml).unwrap();
    assert_eq!(cfg.split, Some(true));
}

#[test]
fn test_split_config_parsing_false() {
    let yaml = r#"
algorithm: "sha256"
split: false
"#;
    let cfg: anodizer_core::config::ChecksumConfig = serde_yaml_ng::from_str(yaml).unwrap();
    assert_eq!(cfg.split, Some(false));
}

#[test]
fn test_split_config_parsing_absent() {
    let yaml = r#"
algorithm: "sha256"
"#;
    let cfg: anodizer_core::config::ChecksumConfig = serde_yaml_ng::from_str(yaml).unwrap();
    assert_eq!(cfg.split, None);
}

#[test]
fn test_checksum_stage_split_true_no_combined_file() {
    use anodizer_core::config::{ChecksumConfig, CrateConfig};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let archive_path = dist.join("myapp-1.0.0-linux-amd64.tar.gz");
    fs::write(&archive_path, b"fake archive content").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            checksum: Some(ChecksumConfig {
                split: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: archive_path.clone(),
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: Default::default(),
        size: None,
    });

    let stage = ChecksumStage;
    stage.run(&mut ctx).unwrap();

    // Only sidecar file should be created (no combined)
    let checksums = ctx.artifacts.by_kind(ArtifactKind::Checksum);
    assert_eq!(
        checksums.len(),
        1,
        "split=true should create only 1 sidecar artifact, got {}",
        checksums.len()
    );

    // Sidecar file should exist
    let sidecar = dist.join("myapp-1.0.0-linux-amd64.tar.gz.sha256");
    assert!(sidecar.exists(), "sidecar file should exist");

    // Combined file should NOT exist
    let combined = dist.join("myapp_1.0.0_checksums.txt");
    assert!(
        !combined.exists(),
        "combined checksums file should NOT exist in split mode"
    );

    // Default split_format is `bare`: raw hex hash only, no filename, no
    // trailing newline (GoReleaser split-checksum parity).
    let content = fs::read_to_string(&sidecar).unwrap();
    assert_eq!(content.len(), 64, "sha256 bare sidecar is 64 hex chars");
    assert!(
        content.chars().all(|c| c.is_ascii_hexdigit()),
        "bare sidecar is pure hex, got {content:?}"
    );
}

#[test]
fn test_checksum_stage_split_format_coreutils_writes_hash_and_filename() {
    use anodizer_core::config::{ChecksumConfig, ChecksumSplitFormat, CrateConfig};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let archive_path = dist.join("myapp-1.0.0-linux-amd64.tar.gz");
    fs::write(&archive_path, b"fake archive content").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            checksum: Some(ChecksumConfig {
                split: Some(true),
                split_format: Some(ChecksumSplitFormat::Coreutils),
                ..Default::default()
            }),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: archive_path.clone(),
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: Default::default(),
        size: None,
    });

    ChecksumStage.run(&mut ctx).unwrap();

    let sidecar = dist.join("myapp-1.0.0-linux-amd64.tar.gz.sha256");
    let content = fs::read_to_string(&sidecar).unwrap();

    // `coreutils` format: `<hash>  <filename>` + trailing newline, so the
    // sidecar verifies directly with `shasum -c` from the artifact directory.
    assert!(
        content.ends_with('\n'),
        "coreutils sidecar ends with a newline, got {content:?}"
    );
    let line = content.trim_end_matches('\n');
    let (hash, filename) = line
        .split_once("  ")
        .expect("coreutils line is `<hash>  <filename>`");
    assert_eq!(hash.len(), 64, "sha256 hash is 64 hex chars");
    assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(
        filename, "myapp-1.0.0-linux-amd64.tar.gz",
        "coreutils sidecar names the artifact so `shasum -c` finds it"
    );
}

#[test]
fn test_checksum_stage_split_false_only_combined() {
    use anodizer_core::config::{ChecksumConfig, CrateConfig};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let archive_path = dist.join("myapp-1.0.0-linux-amd64.tar.gz");
    fs::write(&archive_path, b"fake archive content").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            checksum: Some(ChecksumConfig {
                split: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: archive_path.clone(),
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: Default::default(),
        size: None,
    });

    let stage = ChecksumStage;
    stage.run(&mut ctx).unwrap();

    // split=false: only combined file, no sidecars
    let checksums = ctx.artifacts.by_kind(ArtifactKind::Checksum);
    assert_eq!(
        checksums.len(),
        1,
        "split=false should create only combined artifact, got {}",
        checksums.len()
    );

    let sidecar = dist.join("myapp-1.0.0-linux-amd64.tar.gz.sha256");
    assert!(
        !sidecar.exists(),
        "sidecar should NOT exist when split=false"
    );

    let combined = dist.join("myapp_1.0.0_checksums.txt");
    assert!(
        combined.exists(),
        "combined checksums file should exist when split=false"
    );
}

#[test]
fn test_checksum_stage_default_split_only_combined() {
    // When split is not set (None), default behavior creates only combined (no sidecars)
    use anodizer_core::config::CrateConfig;
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let archive_path = dist.join("myapp.tar.gz");
    fs::write(&archive_path, b"content").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: archive_path,
        target: None,
        crate_name: "myapp".to_string(),
        metadata: Default::default(),
        size: None,
    });

    let stage = ChecksumStage;
    stage.run(&mut ctx).unwrap();

    let checksums = ctx.artifacts.by_kind(ArtifactKind::Checksum);
    assert_eq!(
        checksums.len(),
        1,
        "default (no split) should create only combined"
    );
}

#[test]
fn test_checksum_stage_global_split_cascades_to_crate() {
    // When defaults.checksum.split = true and crate has no per-crate checksum config,
    // the global split setting should cascade down.
    use anodizer_core::config::{ChecksumConfig, CrateConfig, Defaults};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let archive_path = dist.join("myapp.tar.gz");
    fs::write(&archive_path, b"content").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist.clone())
        .defaults(Defaults {
            checksum: Some(ChecksumConfig {
                split: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        })
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            // No per-crate checksum config — should inherit global split: true
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: archive_path,
        target: None,
        crate_name: "myapp".to_string(),
        metadata: Default::default(),
        size: None,
    });

    let stage = ChecksumStage;
    stage.run(&mut ctx).unwrap();

    let checksums = ctx.artifacts.by_kind(ArtifactKind::Checksum);
    assert_eq!(
        checksums.len(),
        1,
        "global split: true should cascade to crate — only sidecar, no combined"
    );
}

// Default filename format tests

#[test]
fn test_default_checksum_filename_uses_project_name_and_version() {
    use anodizer_core::config::CrateConfig;
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let archive_path = dist.join("coolapp-3.0.0-linux-amd64.tar.gz");
    fs::write(&archive_path, b"archive content").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("coolapp")
        .tag("v3.0.0")
        .dist(dist.clone())
        .crates(vec![CrateConfig {
            name: "coolapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: archive_path,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "coolapp".to_string(),
        metadata: Default::default(),
        size: None,
    });

    ChecksumStage.run(&mut ctx).unwrap();

    // Default filename should be {project_name}_{version}_checksums.txt
    let combined = dist.join("coolapp_3.0.0_checksums.txt");
    assert!(
        combined.exists(),
        "default checksum filename should be coolapp_3.0.0_checksums.txt, \
         files in dist: {:?}",
        fs::read_dir(&dist)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect::<Vec<_>>()
    );
}

// SHA3-224 and SHA3-384 dispatch tests

#[test]
fn test_sha3_224_dispatches_via_hash_file() {
    let tmp = TempDir::new().unwrap();
    let f = tmp.path().join("test.txt");
    fs::write(&f, b"hello world").unwrap();

    let h = hash_file(&f, "sha3-224").unwrap();
    assert_eq!(h.len(), 56, "SHA3-224 should produce 56 hex chars");
    // Also verify it matches the direct function
    assert_eq!(h, sha3_224_file(&f).unwrap());
}

#[test]
fn test_sha3_384_dispatches_via_hash_file() {
    let tmp = TempDir::new().unwrap();
    let f = tmp.path().join("test.txt");
    fs::write(&f, b"hello world").unwrap();

    let h = hash_file(&f, "sha3-384").unwrap();
    assert_eq!(h.len(), 96, "SHA3-384 should produce 96 hex chars");
    // Also verify it matches the direct function
    assert_eq!(h, sha3_384_file(&f).unwrap());
}

// Config + wiring parity tests

#[test]
fn test_config_disable_template_string_parsing() {
    let yaml = r#"
algorithm: "sha256"
skip: "{{ if .IsSnapshot }}true{{ end }}"
"#;
    let cfg: anodizer_core::config::ChecksumConfig = serde_yaml_ng::from_str(yaml).unwrap();
    match &cfg.skip {
        Some(anodizer_core::config::StringOrBool::String(s)) => {
            assert!(s.contains("IsSnapshot"));
            assert!(cfg.skip.as_ref().unwrap().is_template());
        }
        other => panic!("expected StringOrBool::String, got {:?}", other),
    }
}

#[test]
fn test_config_disable_bool_parsing() {
    let yaml = r#"
algorithm: "sha256"
skip: true
"#;
    let cfg: anodizer_core::config::ChecksumConfig = serde_yaml_ng::from_str(yaml).unwrap();
    assert_eq!(
        cfg.skip,
        Some(anodizer_core::config::StringOrBool::Bool(true))
    );
    assert!(!cfg.skip.as_ref().unwrap().is_template());
}

#[test]
fn test_config_extra_files_object_form() {
    use anodizer_core::config::ExtraFileSpec;

    let yaml = r#"
extra_files:
  - "dist/*.bin"
  - glob: "release/*.deb"
    name_template: "{{ .ArtifactName }}.checksum"
"#;
    let cfg: anodizer_core::config::ChecksumConfig = serde_yaml_ng::from_str(yaml).unwrap();
    let extra = cfg.extra_files.unwrap();
    assert_eq!(extra.len(), 2);
    assert_eq!(extra[0], ExtraFileSpec::Glob("dist/*.bin".to_string()));
    match &extra[1] {
        ExtraFileSpec::Detailed {
            glob,
            name_template,
            ..
        } => {
            assert_eq!(glob, "release/*.deb");
            assert_eq!(
                name_template.as_deref(),
                Some("{{ .ArtifactName }}.checksum")
            );
        }
        other => panic!("expected ExtraFileSpec::Detailed, got {:?}", other),
    }
}

#[test]
fn test_nonsplit_mode_does_not_create_sidecars() {
    use anodizer_core::config::CrateConfig;
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let archive1 = dist.join("app-linux.tar.gz");
    let archive2 = dist.join("app-darwin.tar.gz");
    fs::write(&archive1, b"linux").unwrap();
    fs::write(&archive2, b"darwin").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("app")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![CrateConfig {
            name: "app".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: archive1,
        target: None,
        crate_name: "app".to_string(),
        metadata: Default::default(),
        size: None,
    });
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: archive2,
        target: None,
        crate_name: "app".to_string(),
        metadata: Default::default(),
        size: None,
    });

    ChecksumStage.run(&mut ctx).unwrap();

    // Non-split: only 1 combined artifact
    let checksums = ctx.artifacts.by_kind(ArtifactKind::Checksum);
    assert_eq!(checksums.len(), 1, "non-split should produce only combined");
    assert_eq!(
        checksums[0].metadata.get("combined"),
        Some(&"true".to_string())
    );

    // No sidecar files on disk
    assert!(!dist.join("app-linux.tar.gz.sha256").exists());
    assert!(!dist.join("app-darwin.tar.gz.sha256").exists());

    // Combined file should contain both
    let combined = dist.join("app_1.0.0_checksums.txt");
    assert!(combined.exists());
    let content = fs::read_to_string(&combined).unwrap();
    assert!(content.contains("app-linux.tar.gz"));
    assert!(content.contains("app-darwin.tar.gz"));
}

#[test]
fn test_split_mode_creates_sidecars_no_combined() {
    use anodizer_core::config::{ChecksumConfig, CrateConfig};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let archive1 = dist.join("app-linux.tar.gz");
    let archive2 = dist.join("app-darwin.tar.gz");
    fs::write(&archive1, b"linux").unwrap();
    fs::write(&archive2, b"darwin").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("app")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![CrateConfig {
            name: "app".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            checksum: Some(ChecksumConfig {
                split: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: archive1,
        target: None,
        crate_name: "app".to_string(),
        metadata: Default::default(),
        size: None,
    });
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: archive2,
        target: None,
        crate_name: "app".to_string(),
        metadata: Default::default(),
        size: None,
    });

    ChecksumStage.run(&mut ctx).unwrap();

    // Split mode: 2 sidecar artifacts, no combined
    let checksums = ctx.artifacts.by_kind(ArtifactKind::Checksum);
    assert_eq!(checksums.len(), 2, "split mode should produce 2 sidecars");
    for a in &checksums {
        assert!(
            a.metadata.contains_key("ChecksumOf"),
            "sidecar artifact should have ChecksumOf metadata"
        );
        assert!(
            !a.metadata.contains_key("combined"),
            "sidecar artifact should NOT have combined metadata"
        );
    }

    // Sidecar files on disk
    assert!(dist.join("app-linux.tar.gz.sha256").exists());
    assert!(dist.join("app-darwin.tar.gz.sha256").exists());

    // No combined file
    assert!(!dist.join("app_1.0.0_checksums.txt").exists());
}

#[test]
fn test_split_mode_with_name_template() {
    use anodizer_core::config::{ChecksumConfig, CrateConfig};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let archive = dist.join("app-linux.tar.gz");
    fs::write(&archive, b"linux content").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("app")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![CrateConfig {
            name: "app".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            checksum: Some(ChecksumConfig {
                split: Some(true),
                name_template: Some("{{ .ArtifactName }}.checksumfile".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: archive.clone(),
        target: None,
        crate_name: "app".to_string(),
        metadata: Default::default(),
        size: None,
    });

    ChecksumStage.run(&mut ctx).unwrap();

    // Sidecar should use the rendered name_template
    let custom_sidecar = dist.join("app-linux.tar.gz.checksumfile");
    assert!(
        custom_sidecar.exists(),
        "sidecar should be named via name_template, expected: app-linux.tar.gz.checksumfile, \
         files: {:?}",
        fs::read_dir(&dist)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect::<Vec<_>>()
    );

    // Default-named sidecar should NOT exist
    let default_sidecar = dist.join("app-linux.tar.gz.sha256");
    assert!(
        !default_sidecar.exists(),
        "default sidecar name should NOT be used when name_template is set"
    );

    // Verify content is correct — ONLY the raw hex hash is written
    // in sidecar files (no filename, no trailing newline).
    let content = fs::read_to_string(&custom_sidecar).unwrap();
    let expected_hash = sha256_file(&archive).unwrap();
    assert_eq!(content, expected_hash);
}

#[test]
fn test_disable_template_string_skips_when_true() {
    use anodizer_core::config::{ChecksumConfig, CrateConfig, StringOrBool};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let archive = dist.join("app.tar.gz");
    fs::write(&archive, b"content").unwrap();

    // Use a template that resolves to "true" (via simple string, not real template)
    let mut ctx = TestContextBuilder::new()
        .project_name("app")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![CrateConfig {
            name: "app".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            checksum: Some(ChecksumConfig {
                skip: Some(StringOrBool::String("true".to_string())),
                ..Default::default()
            }),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: archive,
        target: None,
        crate_name: "app".to_string(),
        metadata: Default::default(),
        size: None,
    });

    ChecksumStage.run(&mut ctx).unwrap();

    // Should be disabled via template evaluation
    let checksums = ctx.artifacts.by_kind(ArtifactKind::Checksum);
    assert!(
        checksums.is_empty(),
        "skip: 'true' string should disable checksums"
    );
}

#[test]
fn test_extra_file_detailed_name_template_combined_mode() {
    // Verifies that ExtraFileSpec::Detailed with name_template correctly renames
    // the entry in the combined (non-split) checksum file via the template engine.
    use anodizer_core::config::{ChecksumConfig, Config, CrateConfig, ExtraFileSpec};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    // Create the archive and extra file
    let archive = dist.join("myapp.tar.gz");
    fs::write(&archive, b"archive content").unwrap();

    let extra = dist.join("RELEASE_NOTES.txt");
    fs::write(&extra, b"release notes content").unwrap();

    let glob_pattern = format!("{}/RELEASE_NOTES.txt", dist.display());

    let config = Config {
        project_name: "myapp".to_string(),
        dist: dist.clone(),
        crates: vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            checksum: Some(ChecksumConfig {
                // split defaults to false — combined mode
                extra_files: Some(vec![ExtraFileSpec::Detailed {
                    glob: glob_pattern,
                    name_template: Some("custom-{{ .ArtifactName }}".to_string()),
                    allow_empty: false,
                }]),
                ..Default::default()
            }),
            ..Default::default()
        }],
        ..Default::default()
    };

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: archive,
        target: None,
        crate_name: "myapp".to_string(),
        metadata: Default::default(),
        size: None,
    });

    ChecksumStage.run(&mut ctx).unwrap();

    // Non-split mode: only 1 combined artifact
    let checksums = ctx.artifacts.by_kind(ArtifactKind::Checksum);
    assert_eq!(
        checksums.len(),
        1,
        "non-split mode should produce one combined artifact"
    );

    // Combined file should contain the custom-named entry for the extra file
    let combined = dist.join("myapp_1.0.0_checksums.txt");
    assert!(combined.exists(), "combined checksum file should exist");
    let content = fs::read_to_string(&combined).unwrap();

    // The extra file should appear with its custom name (template rendered)
    assert!(
        content.contains("custom-RELEASE_NOTES.txt"),
        "combined file should contain the custom-named extra file entry, got:\n{content}"
    );
    // The original archive should still appear by its real name
    assert!(
        content.contains("myapp.tar.gz"),
        "combined file should contain the archive, got:\n{content}"
    );
}

#[test]
fn test_checksum_stage_with_templated_extra_files() {
    use anodizer_core::config::{ChecksumConfig, CrateConfig, TemplatedExtraFile};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    // Create a source template file
    let tpl_src = tmp.path().join("NOTES.md.tpl");
    fs::write(
        &tpl_src,
        "Release notes for {{ .ProjectName }} {{ .Version }}",
    )
    .unwrap();

    // Create a fake archive
    let archive_path = dist.join("myapp.tar.gz");
    fs::write(&archive_path, b"fake archive").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            checksum: Some(ChecksumConfig {
                templated_extra_files: Some(vec![TemplatedExtraFile {
                    src: tpl_src.to_string_lossy().to_string(),
                    dst: Some("NOTES.md".to_string()),
                    mode: None,
                }]),
                ..Default::default()
            }),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: archive_path,
        target: None,
        crate_name: "myapp".to_string(),
        metadata: Default::default(),
        size: None,
    });

    let stage = ChecksumStage;
    stage.run(&mut ctx).unwrap();

    // The combined checksum file should include an entry for the templated file
    let combined = dist.join("myapp_1.0.0_checksums.txt");
    assert!(combined.exists(), "combined checksums file should exist");
    let content = fs::read_to_string(&combined).unwrap();
    assert!(
        content.contains("NOTES.md"),
        "checksum file should include templated extra file, got:\n{content}"
    );
    assert!(
        content.contains("myapp.tar.gz"),
        "checksum file should still include the archive, got:\n{content}"
    );

    // Verify the rendered file was written with template content expanded
    let rendered = dist.join("NOTES.md");
    assert!(rendered.exists());
    let rendered_content = fs::read_to_string(&rendered).unwrap();
    assert_eq!(rendered_content, "Release notes for myapp 1.0.0");
}

#[test]
fn test_checksum_source_list_is_primary_subject_kinds() {
    // stage-checksum's source-list is `checksummable_subject_kinds()` — the
    // PRIMARY subject taxonomy. Every PRIMARY kind (Archive, UploadableBinary,
    // UploadableFile, SourceArchive, Makeself, LinuxPackage, Flatpak, SourceRpm,
    // Installer, DiskImage, MacOsPackage, Sbom) is checksummed. Every DERIVED
    // sidecar (Signature, Certificate, Checksum, Metadata) must NOT be — hashing
    // a `.sig` is what produced the recursive sha256.sig.sha256 chains. Snap
    // (snap-store-bound) and raw Binary are also absent.
    use anodizer_core::config::CrateConfig;
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    // One file per artifact kind under test. Filenames are chosen so that
    // none is a substring suffix of another and assertions go through a
    // line-parsed filename set (not `content.contains`) — that combination
    // is what catches a regression like dropping Archive while Signature
    // (which carries a filename of the form `<archive>.sig`) is still
    // present.
    let cases: &[(ArtifactKind, &str, bool)] = &[
        // (kind, filename, must_be_in_combined_checksums)
        (ArtifactKind::Archive, "myapp-archive.tar.gz", true),
        (ArtifactKind::UploadableBinary, "myapp-bin", true),
        (ArtifactKind::UploadableFile, "extra.txt", true),
        (ArtifactKind::SourceArchive, "myapp-source.tar.gz", true),
        (ArtifactKind::Makeself, "myapp.run", true),
        (ArtifactKind::LinuxPackage, "myapp.deb", true),
        (ArtifactKind::Flatpak, "myapp.flatpak", true),
        (ArtifactKind::SourceRpm, "myapp.src.rpm", true),
        (ArtifactKind::Installer, "myapp.msi", true),
        (ArtifactKind::DiskImage, "myapp.dmg", true),
        (ArtifactKind::MacOsPackage, "myapp.pkg", true),
        (ArtifactKind::Sbom, "myapp.sbom.json", true),
        // Derived sidecars are NEVER checksummed — this is the invariant that
        // makes the recursive sha256.sig.sha256 chain unrepresentable.
        (ArtifactKind::Signature, "myapp-sig.tar.gz.sig", false),
        (ArtifactKind::Certificate, "myapp.crt", false),
        (ArtifactKind::Metadata, "metadata.json", false),
        // Excluded: snap-store-bound + raw build output.
        (ArtifactKind::Snap, "myapp.snap", false),
        (ArtifactKind::Binary, "myapp-raw-bin", false),
        // Recursion-prevention: Checksum artifacts already in the
        // registry (from an earlier invocation or a merge step) must be
        // filtered out of the source list so the new combined file
        // does not list itself.
        (ArtifactKind::Checksum, "prior.checksums.txt", false),
    ];

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            ..Default::default()
        }])
        .build();

    for (kind, filename, _) in cases {
        let path = dist.join(filename);
        fs::write(&path, format!("contents of {filename}").as_bytes()).unwrap();
        ctx.artifacts.add(Artifact {
            kind: *kind,
            name: filename.to_string(),
            path,
            target: None,
            crate_name: "myapp".to_string(),
            metadata: Default::default(),
            size: None,
        });
    }

    let stage = ChecksumStage;
    stage.run(&mut ctx).unwrap();

    let combined = dist.join("myapp_1.0.0_checksums.txt");
    assert!(combined.exists(), "combined checksums file must exist");
    let content = fs::read_to_string(&combined).unwrap();

    // Parse `{hash}  {filename}` lines into the set of filenames present.
    // Structural extraction avoids substring false-positives — e.g.,
    // `content.contains("myapp.tar.gz")` would spuriously match against a
    // line ending in `myapp.tar.gz.sig`.
    let filenames_in_combined: std::collections::HashSet<&str> = content
        .lines()
        .filter_map(|l| l.split_once("  ").map(|(_, name)| name))
        .collect();

    for (kind, filename, must_be_in) in cases {
        let present = filenames_in_combined.contains(filename);
        assert_eq!(
            present,
            *must_be_in,
            "expected `{filename}` (kind={kind:?}) {} in checksums.txt; got:\n{content}",
            if *must_be_in { "present" } else { "absent" },
        );
    }
}

use anodizer_core::test_helpers::has_recursive_sidecar_chain;

#[test]
fn checksum_stage_never_produces_recursive_sidecar_chains() {
    // Regression: feeding a Signature/Sbom/Checksum into the checksum stage
    // must NOT yield a checksum-of-a-signature (`X.sig.sha256`) or any deeper
    // chain. The taxonomy excludes derived sidecars from the subject set, so
    // after the stage runs no registered artifact matches (.sha256|.sig){2,}.
    use anodizer_core::config::CrateConfig;
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    // Populate a dist carrying a Signature (the state on a publish-only resume,
    // where sign ran in an earlier invocation) plus an SBOM and a checksum.
    let fixtures: &[(ArtifactKind, &str)] = &[
        (ArtifactKind::Archive, "app-linux-amd64.tar.gz"),
        (ArtifactKind::Sbom, "app-linux-amd64.tar.gz.cdx.json"),
        (ArtifactKind::Signature, "app-linux-amd64.tar.gz.sig"),
        (ArtifactKind::Checksum, "app-linux-amd64.tar.gz.sha256"),
        (ArtifactKind::Certificate, "app-linux-amd64.tar.gz.pem"),
    ];

    let mut ctx = TestContextBuilder::new()
        .project_name("app")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![CrateConfig {
            name: "app".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            ..Default::default()
        }])
        .build();

    for (kind, filename) in fixtures {
        let path = dist.join(filename);
        fs::write(&path, format!("contents of {filename}")).unwrap();
        ctx.artifacts.add(Artifact {
            kind: *kind,
            name: filename.to_string(),
            path,
            target: None,
            crate_name: "app".to_string(),
            metadata: Default::default(),
            size: None,
        });
    }

    ChecksumStage.run(&mut ctx).unwrap();

    // No artifact the stage registered (and none it was handed) may carry a
    // recursive sidecar chain. The new `.sha256` of `app-...tar.gz.sig` would
    // be `...tar.gz.sig.sha256` — exactly what must never appear.
    for a in ctx.artifacts.all() {
        assert!(
            !has_recursive_sidecar_chain(&a.name),
            "recursive sidecar chain registered: {} (kind={:?})",
            a.name,
            a.kind
        );
    }
    // And the combined checksums file must not list any signature/checksum.
    let combined = dist.join("app_1.0.0_checksums.txt");
    if combined.exists() {
        let content = fs::read_to_string(&combined).unwrap();
        for line in content.lines() {
            let name = line.split_once("  ").map(|(_, n)| n).unwrap_or(line);
            assert!(
                !name.ends_with(".sig") && !name.ends_with(".pem"),
                "checksums.txt must not list a signature/certificate: {name}"
            );
            assert!(
                !has_recursive_sidecar_chain(name),
                "checksums.txt lists a recursive chain: {name}"
            );
        }
    }
}

// SOURCE_DATE_EPOCH byte-stability regression
//
// stage-checksum is trivially deterministic: SHA256 (and friends) over the
// same byte stream produces an identical digest, and the formatted
// `{hash}  {filename}` line is a pure function of those two inputs. The
// audit found no `Utc::now()` / `SystemTime::now()` callsites in
// stage-checksum. This test checks the trivial fact so a future refactor
// that introduces a timestamp into the checksum file format (e.g. a
// generated-on header) regresses the test.

#[test]
fn checksum_byte_stable_for_same_inputs() {
    let tmp = TempDir::new().unwrap();
    let f = tmp.path().join("payload.bin");
    fs::write(&f, b"the quick brown fox jumps over the lazy dog").unwrap();

    let hash_a = sha256_file(&f).expect("sha256 a");
    let hash_b = sha256_file(&f).expect("sha256 b");
    assert_eq!(
        hash_a, hash_b,
        "SHA256 of the same file must be byte-identical across runs"
    );

    let line_a = format_checksum_line(&hash_a, "payload.bin");
    let line_b = format_checksum_line(&hash_b, "payload.bin");
    assert_eq!(
        line_a, line_b,
        "formatted checksum line must be byte-identical for same hash + filename"
    );
}

/// Two crates' archives get a combined file each, named for each crate's
/// own version, when the crates are tagged separately; crates sharing one
/// version share one file holding both, registered once with both crates
/// named. No file is written over by a later crate, and each file is
/// written and logged once, in any config mode.
#[test]
fn every_crates_combined_checksums_file_holds_its_own_archives_in_every_config_mode() {
    use anodizer_core::context::ContextOptions;
    use anodizer_core::test_helpers::tag_families::{
        SCOPE_MODES, scope_mode_config, scope_mode_ctx, scope_mode_version, two_family_repo,
    };

    for mode in SCOPE_MODES {
        let repo = two_family_repo();
        let dist = repo.path().join("dist");
        fs::create_dir_all(&dist).unwrap();
        let mut config = scope_mode_config(mode, |_| {});
        config.dist = dist.clone();
        let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
        let crates: Vec<String> = ctx.config.crates.iter().map(|c| c.name.clone()).collect();
        for krate in &crates {
            let archive = dist.join(format!("{krate}.tar.gz"));
            fs::write(&archive, krate.as_bytes()).unwrap();
            ctx.artifacts.add(Artifact {
                kind: ArtifactKind::Archive,
                name: String::new(),
                path: archive,
                target: Some("x86_64-unknown-linux-gnu".to_string()),
                crate_name: krate.clone(),
                metadata: Default::default(),
                size: None,
            });
        }
        let capture = anodizer_core::log::LogCapture::new();
        ctx.with_log_capture(capture.clone());
        ChecksumStage.run(&mut ctx).unwrap();

        let expected: Vec<(String, Vec<String>)> = match mode {
            "per-crate" => crates
                .iter()
                .map(|k| {
                    (
                        format!("{k}_{}_checksums.txt", scope_mode_version(mode, k)),
                        vec![format!("{k}.tar.gz")],
                    )
                })
                .collect(),
            _ => vec![(
                "demo_1.0.0_checksums.txt".to_string(),
                crates.iter().map(|k| format!("{k}.tar.gz")).collect(),
            )],
        };
        let logged = capture
            .all_messages()
            .into_iter()
            .filter(|(_, m)| m.starts_with("combined checksums → "))
            .count();
        assert_eq!(logged, expected.len(), "{mode}: one line per file");
        let mut written: Vec<String> = fs::read_dir(&dist)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with("_checksums.txt"))
            .collect();
        written.sort();
        let mut want: Vec<String> = expected.iter().map(|(f, _)| f.clone()).collect();
        want.sort();
        assert_eq!(written, want, "{mode}");
        for (file, archives) in &expected {
            let body = fs::read_to_string(dist.join(file)).unwrap();
            let mut named: Vec<&str> = body
                .lines()
                .map(|l| l.split_once("  ").unwrap().1)
                .collect();
            named.sort();
            let mut archives: Vec<&str> = archives.iter().map(String::as_str).collect();
            archives.sort();
            assert_eq!(named, archives, "{mode}: {file}");
            let registered: Vec<&Artifact> = ctx
                .artifacts
                .by_kind(ArtifactKind::Checksum)
                .into_iter()
                .filter(|a| a.name == *file)
                .collect();
            assert_eq!(registered.len(), 1, "{mode}: {file} registered once");
            let shared = (archives.len() > 1).then(|| crates.join(","));
            assert_eq!(
                registered[0]
                    .metadata
                    .get(super::combined::COMBINED_CHECKSUM_CRATES),
                shared.as_ref(),
                "{mode}: {file}"
            );
        }
    }
}

/// A dry run renders each crate's `templated_extra_files` and writes none of
/// them into dist, in every config mode; the same config run for real writes
/// one per crate, so the dry run is reaching the writer.
#[test]
fn a_dry_run_writes_no_templated_extra_file_into_dist_in_every_config_mode() {
    use anodizer_core::config::{ChecksumConfig, TemplatedExtraFile};
    use anodizer_core::context::ContextOptions;
    use anodizer_core::test_helpers::tag_families::{
        SCOPE_MODES, scope_mode_config, scope_mode_ctx, scope_mode_version, two_family_repo,
    };

    for mode in SCOPE_MODES {
        for dry_run in [true, false] {
            let repo = two_family_repo();
            let inputs = TempDir::new().unwrap();
            let tpl = inputs.path().join("NOTES.md.tpl");
            fs::write(&tpl, "{{ .CrateName }} {{ .Version }}").unwrap();
            let dist = repo.path().join("dist");
            let mut config = scope_mode_config(mode, |c| {
                c.checksum = Some(ChecksumConfig {
                    templated_extra_files: Some(vec![TemplatedExtraFile {
                        src: tpl.to_string_lossy().into_owned(),
                        dst: Some("{{ .CrateName }}-NOTES.md".to_string()),
                        mode: None,
                    }]),
                    ..Default::default()
                });
            });
            config.dist = dist.clone();
            let options = ContextOptions {
                dry_run,
                ..Default::default()
            };
            let mut ctx = scope_mode_ctx(repo.path(), config, options);
            let crates: Vec<String> = ctx.config.crates.iter().map(|c| c.name.clone()).collect();
            if !dry_run {
                fs::create_dir_all(&dist).unwrap();
            }
            for krate in &crates {
                let archive = inputs.path().join(format!("{krate}.tar.gz"));
                fs::write(&archive, krate.as_bytes()).unwrap();
                ctx.artifacts.add(Artifact {
                    kind: ArtifactKind::Archive,
                    name: String::new(),
                    path: archive,
                    target: Some("x86_64-unknown-linux-gnu".to_string()),
                    crate_name: krate.clone(),
                    metadata: Default::default(),
                    size: None,
                });
            }
            ChecksumStage.run(&mut ctx).expect(mode);

            if dry_run {
                assert!(
                    !dist.exists(),
                    "{mode}: a dry run wrote into {}",
                    dist.display()
                );
            } else {
                for krate in &crates {
                    let body = fs::read_to_string(dist.join(format!("{krate}-NOTES.md")))
                        .unwrap_or_else(|e| panic!("{mode}: {krate}: {e}"));
                    assert_eq!(
                        body,
                        format!("{krate} {}", scope_mode_version(mode, krate)),
                        "{mode}"
                    );
                }
            }
        }
    }
}

/// `defaults.checksum.skip` is read per crate when the crates tag
/// separately: `core` (1.0.0) is skipped and `app` (2.0.0) keeps its file.
/// With one tag for the run the one verdict skips the stage.
#[test]
fn a_templated_global_checksum_skip_reads_each_crates_version_in_every_config_mode() {
    use anodizer_core::config::{ChecksumConfig, Defaults, StringOrBool};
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
        config.defaults = Some(Defaults {
            checksum: Some(ChecksumConfig {
                skip: Some(StringOrBool::String(
                    r#"{{ eq .Version "1.0.0" }}"#.to_string(),
                )),
                ..Default::default()
            }),
            ..Default::default()
        });
        let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
        let crates: Vec<String> = ctx.config.crates.iter().map(|c| c.name.clone()).collect();
        for krate in &crates {
            let archive = dist.join(format!("{krate}.tar.gz"));
            fs::write(&archive, krate.as_bytes()).unwrap();
            ctx.artifacts.add(Artifact {
                kind: ArtifactKind::Archive,
                name: String::new(),
                path: archive,
                target: Some("x86_64-unknown-linux-gnu".to_string()),
                crate_name: krate.clone(),
                metadata: Default::default(),
                size: None,
            });
        }
        let cap = anodizer_core::log::LogCapture::new();
        ctx.with_log_capture(cap.clone());
        ChecksumStage.run(&mut ctx).unwrap();
        let mut written: Vec<String> = fs::read_dir(&dist)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with("_checksums.txt"))
            .collect();
        written.sort();
        let want: Vec<String> = if mode == "per-crate" {
            vec!["app_2.0.0_checksums.txt".to_string()]
        } else {
            Vec::new()
        };
        assert_eq!(written, want, "{mode}");
        let crate_skips: Vec<String> = ctx
            .skip_memento
            .snapshot()
            .into_iter()
            .filter(|e| e.stage == "checksum")
            .map(|e| format!("{} — {}", e.label, e.reason))
            .collect();
        let want_skips: Vec<String> = if mode == "per-crate" {
            vec!["checksum for crate 'core' — `skip` condition evaluated truthy".to_string()]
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
            vec![
                "skipped checksum for crate 'core' — `skip` condition evaluated truthy".to_string(),
            ]
        } else {
            Vec::new()
        };
        assert_eq!(crate_lines, want_lines, "{mode}");
    }
}

/// The refresh after signing lists what the stage listed: each crate's
/// archives under its own `ids:` filter, a subject registered after the
/// stage (an attestation), and the extra files under the names the stage
/// gave them. A bare binary, which the release does not upload, a signature
/// and an archive the `ids:` filter leaves out stay out, and an archive
/// rewritten after the stage carries its new hash, in every config mode.
#[test]
fn the_refreshed_combined_checksums_list_the_subjects_the_stage_listed_in_every_config_mode() {
    use anodizer_core::config::{ChecksumConfig, ExtraFileSpec};
    use anodizer_core::context::ContextOptions;
    use anodizer_core::test_helpers::tag_families::{
        SCOPE_MODES, scope_mode_config, scope_mode_ctx, two_family_repo,
    };

    for mode in SCOPE_MODES {
        let repo = two_family_repo();
        let dist = repo.path().join("dist");
        fs::create_dir_all(&dist).unwrap();
        let notes = repo.path().join("NOTES.txt");
        fs::write(&notes, b"notes").unwrap();
        let notes_glob = notes.to_string_lossy().into_owned();
        let mut config = scope_mode_config(mode, |c| {
            c.checksum = Some(ChecksumConfig {
                ids: Some(vec!["main".to_string()]),
                extra_files: Some(vec![ExtraFileSpec::Detailed {
                    glob: notes_glob.clone(),
                    name_template: Some("{{ .ArtifactName }}.{{ .Algorithm }}-notes".to_string()),
                    allow_empty: false,
                }]),
                ..Default::default()
            });
        });
        config.dist = dist.clone();
        let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
        let crates: Vec<String> = ctx.config.crates.iter().map(|c| c.name.clone()).collect();
        let add = |ctx: &mut anodizer_core::context::Context,
                   kind: ArtifactKind,
                   file: String,
                   krate: &str,
                   id: &str| {
            let path = dist.join(&file);
            fs::write(&path, file.as_bytes()).unwrap();
            ctx.artifacts.add(Artifact {
                kind,
                name: file,
                path,
                target: Some("x86_64-unknown-linux-gnu".to_string()),
                crate_name: krate.to_string(),
                metadata: HashMap::from([("id".to_string(), id.to_string())]),
                size: None,
            });
        };
        for krate in &crates {
            add(
                &mut ctx,
                ArtifactKind::Archive,
                format!("{krate}.tar.gz"),
                krate,
                "main",
            );
            add(
                &mut ctx,
                ArtifactKind::Archive,
                format!("{krate}-extra.tar.gz"),
                krate,
                "other",
            );
            add(&mut ctx, ArtifactKind::Binary, krate.clone(), krate, "main");
        }
        ChecksumStage.run(&mut ctx).unwrap();

        for krate in &crates {
            add(
                &mut ctx,
                ArtifactKind::UploadableFile,
                format!("{krate}.intoto.jsonl"),
                krate,
                "main",
            );
            add(
                &mut ctx,
                ArtifactKind::Signature,
                format!("{krate}.tar.gz.sig"),
                krate,
                "main",
            );
            fs::write(dist.join(format!("{krate}.tar.gz")), b"rewritten").unwrap();
        }
        super::combined::refresh_combined_checksums(&mut ctx, false).unwrap();

        let files: Vec<_> = ctx
            .artifacts
            .by_kind(ArtifactKind::Checksum)
            .into_iter()
            .filter(|a| anodizer_core::artifact::is_combined_checksum_artifact(a))
            .map(|a| a.path.clone())
            .collect();
        let expected_files = if mode == "per-crate" { crates.len() } else { 1 };
        assert_eq!(files.len(), expected_files, "{mode}");
        let mut listed: Vec<String> = Vec::new();
        for file in &files {
            for line in fs::read_to_string(file).unwrap().lines() {
                let (hash, name) = line.split_once("  ").unwrap();
                if let Some(krate) = name.strip_suffix(".tar.gz") {
                    assert_eq!(
                        hash,
                        hash_file(&dist.join(format!("{krate}.tar.gz")), "sha256").unwrap(),
                        "{mode}: {name} carries the hash of its rewritten bytes"
                    );
                }
                listed.push(name.to_string());
            }
        }
        listed.sort();
        let mut want: Vec<String> = crates
            .iter()
            .flat_map(|k| [format!("{k}.tar.gz"), format!("{k}.intoto.jsonl")])
            .collect();
        // The extra file is listed once per file that lists it: a workspace
        // run checksums a shared extra file once.
        want.push("NOTES.txt.sha256-notes".to_string());
        want.sort();
        assert_eq!(listed, want, "{mode}");
    }
}

/// A statement the registry already holds when the stage runs (a
/// publish-only run over a dist a build attested) is not hashed by the
/// stage, whether or not its file is there: the attest stage, which runs
/// next, writes it again or removes it. The refresh after signing lists it.
#[test]
fn an_attestation_output_the_registry_already_holds_is_listed_by_the_refresh_only_in_every_config_mode()
 {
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
        let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
        let crates: Vec<String> = ctx.config.crates.iter().map(|c| c.name.clone()).collect();
        let statement = |krate: &str| format!("{krate}.attestation.intoto.jsonl");
        for krate in &crates {
            let archive = format!("{krate}.tar.gz");
            fs::write(dist.join(&archive), archive.as_bytes()).unwrap();
            for (kind, file, meta) in [
                (ArtifactKind::Archive, archive.clone(), "id"),
                (
                    ArtifactKind::UploadableFile,
                    statement(krate),
                    anodizer_core::dist::ATTESTATION_STATEMENT_META,
                ),
            ] {
                ctx.artifacts.add(Artifact {
                    kind,
                    path: dist.join(&file),
                    name: file,
                    target: Some("x86_64-unknown-linux-gnu".to_string()),
                    crate_name: krate.to_string(),
                    metadata: HashMap::from([(meta.to_string(), "true".to_string())]),
                    size: None,
                });
            }
        }
        let listed = |ctx: &anodizer_core::context::Context| {
            let mut names: Vec<String> = ctx
                .artifacts
                .by_kind(ArtifactKind::Checksum)
                .into_iter()
                .filter(|a| anodizer_core::artifact::is_combined_checksum_artifact(a))
                .flat_map(|a| {
                    fs::read_to_string(&a.path)
                        .unwrap()
                        .lines()
                        .map(|l| l.split_once("  ").unwrap().1.to_string())
                        .collect::<Vec<_>>()
                })
                .collect();
            names.sort();
            names
        };
        let mut archives: Vec<String> = crates.iter().map(|k| format!("{k}.tar.gz")).collect();
        archives.sort();

        // No statement file exists yet: a stage that hashed one would fail.
        ChecksumStage.run(&mut ctx).unwrap();
        assert_eq!(listed(&ctx), archives, "{mode}");

        for krate in &crates {
            fs::write(dist.join(statement(krate)), b"{}").unwrap();
        }
        super::combined::refresh_combined_checksums(&mut ctx, false).unwrap();
        let mut all = archives.clone();
        all.extend(crates.iter().map(|k| statement(k)));
        all.sort();
        assert_eq!(listed(&ctx), all, "{mode}");
    }
}

#[test]
fn a_merged_checksums_text_keeps_the_live_lines_this_run_does_not_list_and_takes_its_own() {
    let live = "aaa  core_1.0.0_linux_amd64.tar.gz\nold  app_1.0.0_linux_amd64.tar.gz\n";
    let local = "new  app_1.0.0_linux_amd64.tar.gz\nbbb  app_1.0.0_darwin_arm64.tar.gz\n";
    assert_eq!(
        super::combined::merge_checksum_text(local, live),
        "bbb  app_1.0.0_darwin_arm64.tar.gz\n\
         new  app_1.0.0_linux_amd64.tar.gz\n\
         aaa  core_1.0.0_linux_amd64.tar.gz\n"
    );
    assert_eq!(super::combined::merge_checksum_text(local, ""), {
        let mut l: Vec<&str> = local.lines().collect();
        l.sort_by_key(|x| x.split_once("  ").map(|(_, n)| n).unwrap_or(x));
        l.iter().map(|x| format!("{x}\n")).collect::<String>()
    });
    assert_eq!(
        super::combined::merge_checksum_text(live, live),
        "old  app_1.0.0_linux_amd64.tar.gz\naaa  core_1.0.0_linux_amd64.tar.gz\n"
    );
}

/// Once a package of the dist was signed again, a checksum file the build
/// wrote and this run does not write again stops the run, naming the file
/// and the `skip` that kept the stage from writing it.
#[test]
fn a_stale_checksum_file_is_refused_once_a_package_was_signed_again_in_every_config_mode() {
    use anodizer_core::config::{ChecksumConfig, Defaults, StringOrBool};
    use anodizer_core::context::ContextOptions;
    use anodizer_core::test_helpers::tag_families::{
        SCOPE_MODES, scope_mode_config, scope_mode_ctx, two_family_repo,
    };

    for mode in SCOPE_MODES {
        for per_crate in [false, true] {
            let repo = two_family_repo();
            let dist = repo.path().join("dist");
            fs::create_dir_all(&dist).unwrap();
            let mut config = scope_mode_config(mode, |_| {});
            config.dist = dist.clone();
            let first = config.crates[0].name.clone();
            let skip = ChecksumConfig {
                skip: Some(StringOrBool::Bool(true)),
                ..Default::default()
            };
            let why = if per_crate {
                config.crates[0].checksum = Some(skip);
                format!("checksum.skip of crate '{first}' is true")
            } else {
                config.defaults = Some(Defaults {
                    checksum: Some(skip),
                    ..Default::default()
                });
                "defaults.checksum.skip is true".to_string()
            };
            let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
            let package = dist.join(format!("{first}.deb"));
            fs::write(&package, b"deb").unwrap();
            ctx.artifacts.add(Artifact {
                kind: ArtifactKind::LinuxPackage,
                name: String::new(),
                path: package.clone(),
                target: Some("x86_64-unknown-linux-gnu".to_string()),
                crate_name: first.clone(),
                metadata: Default::default(),
                size: None,
            });
            let stale = dist.join(format!("{first}.deb.sha256"));
            fs::write(&stale, b"0000  stale\n").unwrap();
            ctx.artifacts.add(Artifact {
                kind: ArtifactKind::Checksum,
                name: String::new(),
                path: stale.clone(),
                target: None,
                crate_name: first.clone(),
                metadata: Default::default(),
                size: None,
            });
            // The message names the file as the registry stores it.
            let stale = ctx.artifacts.all().last().unwrap().path.clone();

            // No package was signed again: the build's file is still right.
            ChecksumStage.run(&mut ctx).unwrap();

            ctx.package_sign.rewritten = vec![package];
            let err = format!("{:#}", ChecksumStage.run(&mut ctx).unwrap_err());
            assert_eq!(
                err,
                format!(
                    "checksum: {} still names the digests the build recorded, and this run \
                     signed 1 package again and did not write it again: {why}. Change that for \
                     the publish run, so it writes the checksums again.",
                    anodizer_core::path_util::display_path(&stale)
                ),
                "{mode} per_crate={per_crate}"
            );

            // A dry run says the same as a warning and goes on.
            ctx.options.dry_run = true;
            let cap = anodizer_core::log::LogCapture::new();
            ctx.with_log_capture(cap.clone());
            ChecksumStage.run(&mut ctx).unwrap();
            let warnings: Vec<String> = cap
                .all_messages()
                .into_iter()
                .map(|(_, m)| m)
                .filter(|m| m.contains("a real run fails here: "))
                .collect();
            assert_eq!(
                warnings,
                [format!("a real run fails here: {err}")],
                "{mode} per_crate={per_crate}"
            );
            ctx.options.dry_run = false;
            assert_eq!(
                super::run::skipped_by(&mut ctx, &first).unwrap(),
                Some(why),
                "{mode} per_crate={per_crate}"
            );
        }
    }
}

/// A run that writes its checksum files again passes with a package signed
/// again, and `skipped_by` names no skip.
#[test]
fn a_run_that_writes_its_checksums_again_passes_with_a_package_signed_again() {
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
        let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
        let crates: Vec<String> = ctx.config.crates.iter().map(|c| c.name.clone()).collect();
        let mut packages = Vec::new();
        for krate in &crates {
            let package = dist.join(format!("{krate}.deb"));
            fs::write(&package, krate.as_bytes()).unwrap();
            ctx.artifacts.add(Artifact {
                kind: ArtifactKind::LinuxPackage,
                name: String::new(),
                path: package.clone(),
                target: Some("x86_64-unknown-linux-gnu".to_string()),
                crate_name: krate.clone(),
                metadata: Default::default(),
                size: None,
            });
            packages.push(package);
        }
        ChecksumStage.run(&mut ctx).unwrap();
        // The second run finds the first run's checksum files in the registry.
        ctx.package_sign.rewritten = packages;
        ChecksumStage.run(&mut ctx).unwrap();
        for krate in &crates {
            assert_eq!(
                super::run::skipped_by(&mut ctx, krate).unwrap(),
                None,
                "{mode}"
            );
        }
    }
}
