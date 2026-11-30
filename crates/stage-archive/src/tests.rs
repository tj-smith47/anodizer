#![cfg(test)]
#![allow(clippy::field_reassign_with_default)]

use std::collections::HashMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};

use tempfile::TempDir;

use anodizer_core::artifact::{Artifact, ArtifactKind};
use anodizer_core::config::{ArchiveConfig, ArchivesConfig, FormatOverride};
use anodizer_core::stage::Stage;

use crate::entries::{ArchiveEntry, deduplicate_entries, sort_entries};
use crate::file_specs::{render_file_info, resolve_default_extra_files};
use crate::formats::{
    self, copy_binary, create_gz, create_tar, create_tar_gz, create_tar_xz, create_tar_zst,
    create_xz, create_zip, resolve_glob_patterns,
};
use crate::{
    ArchiveStage, default_binary_name_template, default_name_template, resolve_file_specs,
};

/// The stage's own format resolution, driven through the shared resolver with
/// an entry that sets no `formats:` of its own — so an override list and the
/// project-wide default are the only inputs, the shape these cases test.
fn formats_for_target(
    target: &str,
    default_format: &str,
    overrides: &[FormatOverride],
) -> Vec<String> {
    anodizer_core::archive_name::archive_formats_for_target(
        &ArchiveConfig::default(),
        target,
        overrides,
        default_format,
    )
}

fn format_for_target(target: &str, default_format: &str, overrides: &[FormatOverride]) -> String {
    anodizer_core::archive_name::archive_format_for_target(
        &ArchiveConfig::default(),
        target,
        overrides,
        default_format,
    )
}

fn reproducible_workspace_ctx(sde: Option<&str>) -> anodizer_core::context::Context {
    let mut builder = anodizer_core::test_helpers::TestContextBuilder::new().workspaces(vec![
        anodizer_core::config::WorkspaceConfig {
            name: "ws".to_string(),
            crates: vec![anodizer_core::config::CrateConfig {
                name: "ws-only".to_string(),
                path: ".".to_string(),
                builds: Some(vec![anodizer_core::config::BuildConfig {
                    reproducible: Some(true),
                    ..Default::default()
                }]),
                ..Default::default()
            }],
            ..Default::default()
        },
    ]);
    if let Some(sde) = sde {
        builder = builder.env("SOURCE_DATE_EPOCH", sde);
    }
    let mut ctx = builder.build();
    ctx.template_vars_mut().set("CommitTimestamp", "1700000000");
    ctx
}

#[test]
fn archive_mtime_is_source_date_epoch_when_set_even_for_a_reproducible_build() {
    // A reproducible build stamps its binary from SOURCE_DATE_EPOCH first,
    // so the archive holding it must carry the same date.
    let ctx = reproducible_workspace_ctx(Some("1767225600"));
    assert_eq!(
        ctx.resolve_reproducible_mtime().unwrap(),
        Some(1_767_225_600)
    );
}

#[test]
fn archive_mtime_falls_back_to_the_commit_timestamp() {
    let ctx = reproducible_workspace_ctx(None);
    assert_eq!(
        ctx.resolve_reproducible_mtime().unwrap(),
        Some(1_700_000_000)
    );
}

#[test]
fn test_create_tar_gz() {
    let tmp = TempDir::new().unwrap();
    let bin_path = tmp.path().join("mybin");
    fs::write(&bin_path, b"binary content").unwrap();

    let archive_path = tmp.path().join("mybin.tar.gz");
    create_tar_gz(&[&bin_path], &archive_path, None, None, None, None).unwrap();

    assert!(archive_path.exists());
    assert!(fs::metadata(&archive_path).unwrap().len() > 0);
}

#[test]
fn test_create_zip() {
    let tmp = TempDir::new().unwrap();
    let bin_path = tmp.path().join("mybin.exe");
    fs::write(&bin_path, b"binary content").unwrap();

    let archive_path = tmp.path().join("mybin.zip");
    create_zip(&[&bin_path], &archive_path, None, None).unwrap();

    assert!(archive_path.exists());
    assert!(fs::metadata(&archive_path).unwrap().len() > 0);
}

#[test]
fn test_format_for_target() {
    assert_eq!(
        format_for_target("x86_64-unknown-linux-gnu", "tar.gz", &[]),
        "tar.gz"
    );
    assert_eq!(
        format_for_target(
            "x86_64-pc-windows-msvc",
            "tar.gz",
            &[FormatOverride {
                os: "windows".to_string(),
                formats: Some(vec!["zip".to_string()]),
            }]
        ),
        "zip"
    );
}

// New tests: tar.xz

#[test]
fn test_create_tar_xz() {
    let tmp = TempDir::new().unwrap();
    let bin_path = tmp.path().join("mybin");
    fs::write(&bin_path, b"binary content for xz").unwrap();

    let archive_path = tmp.path().join("mybin.tar.xz");
    create_tar_xz(&[&bin_path], &archive_path, None, None, None, None).unwrap();

    assert!(archive_path.exists());
    let len = fs::metadata(&archive_path).unwrap().len();
    assert!(len > 0, "tar.xz archive should not be empty");

    // The tar must decompress and read back
    let file = File::open(&archive_path).unwrap();
    let dec = xz2::read::XzDecoder::new(file);
    let mut tar = tar::Archive::new(dec);
    let entries: Vec<_> = tar.entries().unwrap().collect();
    assert_eq!(entries.len(), 1);
    let entry = entries.into_iter().next().unwrap().unwrap();
    assert_eq!(entry.path().unwrap().to_str().unwrap(), "mybin");
}

// New tests: tar.zst

#[test]
fn test_create_tar_zst() {
    let tmp = TempDir::new().unwrap();
    let bin_path = tmp.path().join("mybin");
    fs::write(&bin_path, b"binary content for zstd").unwrap();

    let archive_path = tmp.path().join("mybin.tar.zst");
    create_tar_zst(&[&bin_path], &archive_path, None, None, None, None).unwrap();

    assert!(archive_path.exists());
    let len = fs::metadata(&archive_path).unwrap().len();
    assert!(len > 0, "tar.zst archive should not be empty");

    // The tar must decompress and read back
    let file = File::open(&archive_path).unwrap();
    let dec = zstd::Decoder::new(file).unwrap();
    let mut tar = tar::Archive::new(dec);
    let entries: Vec<_> = tar.entries().unwrap().collect();
    assert_eq!(entries.len(), 1);
    let entry = entries.into_iter().next().unwrap().unwrap();
    assert_eq!(entry.path().unwrap().to_str().unwrap(), "mybin");
}

// New tests: binary format (copy)

#[test]
fn test_copy_binary_single() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("myapp");
    fs::write(&src, b"actual binary bytes").unwrap();

    let dest = tmp.path().join("dist").join("myapp");
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    copy_binary(&src, &dest).unwrap();

    assert!(dest.exists());
    assert_eq!(fs::read(&dest).unwrap(), b"actual binary bytes");
}

// New tests: glob pattern resolution

/// A single license/readme/changelog file produces exactly one
/// resolved entry, regardless of which case glob hit it first. The dedup
/// logic in `resolve_default_extra_files` (HashSet on resolved path)
/// must collapse the two case-globs that resolve to the same file on
/// case-insensitive filesystems (macOS HFS+, Windows NTFS default).
#[test]
fn test_resolve_default_extra_files_dedup_single_file() {
    let tmp = TempDir::new().unwrap();
    // Just one license file. On both case-sensitive and case-insensitive
    // filesystems, the resolver should return exactly one entry —
    // the lowercase and uppercase globs may or may not BOTH find it,
    // but the result must be deduped.
    fs::write(tmp.path().join("license.txt"), b"mit").unwrap();
    let results = resolve_default_extra_files(tmp.path());
    assert_eq!(
        results.len(),
        1,
        "exactly one entry expected for single license file; got {results:?}"
    );
}

/// Default extra-file glob order is lowercase-first
/// for each of license / readme / changelog. On case-insensitive
/// filesystems where both `LICENSE` and `license` exist, the lowercase
/// glob's first match wins.
#[test]
fn test_resolve_default_extra_files_gr_aligned_lowercase_first() {
    let tmp = TempDir::new().unwrap();
    // Two distinct files with case-different basenames so the test runs
    // on case-sensitive filesystems too — there both files exist; the
    // ordering check is then about the GLOB iteration order, not
    // filesystem case folding.
    fs::write(tmp.path().join("license.txt"), b"a").unwrap();
    fs::write(tmp.path().join("LICENSE.md"), b"b").unwrap();
    fs::write(tmp.path().join("readme.txt"), b"c").unwrap();
    fs::write(tmp.path().join("README.md"), b"d").unwrap();
    fs::write(tmp.path().join("changelog.txt"), b"e").unwrap();
    fs::write(tmp.path().join("CHANGELOG.md"), b"f").unwrap();

    let results = resolve_default_extra_files(tmp.path());
    let names: Vec<String> = results
        .iter()
        .filter_map(|r| {
            r.src
                .file_name()
                .and_then(|n| n.to_str())
                .map(|s| s.to_string())
        })
        .collect();

    // Each of the three lowercase basename should appear before its
    // uppercase counterpart in the resolved order.
    let pos = |name: &str| {
        names
            .iter()
            .position(|n| n == name)
            .unwrap_or_else(|| panic!("{name} missing from resolved list: {names:?}"))
    };
    assert!(
        pos("license.txt") < pos("LICENSE.md"),
        "license.txt must precede LICENSE.md (got {names:?})"
    );
    assert!(
        pos("readme.txt") < pos("README.md"),
        "readme.txt must precede README.md (got {names:?})"
    );
    assert!(
        pos("changelog.txt") < pos("CHANGELOG.md"),
        "changelog.txt must precede CHANGELOG.md (got {names:?})"
    );
}

/// Regression: auto-resolved LICENSE/README/CHANGELOG entries must carry
/// `default: true` so diagnostics can distinguish them from user-specified
/// `files:`. User-configured globs keep `default: false`.
#[test]
fn test_resolve_default_extra_files_marks_default_flag() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("LICENSE"), b"mit").unwrap();
    fs::write(tmp.path().join("README.md"), b"# readme").unwrap();

    let results = resolve_default_extra_files(tmp.path());

    assert!(
        !results.is_empty(),
        "LICENSE and README should be picked up"
    );
    for r in &results {
        assert!(
            r.default,
            "auto-resolved default file must set default=true: {:?}",
            r.src
        );
    }
}

/// Regression: when no extra files are configured, the default-file glob
/// must scope to the crate's directory — never the process CWD. Otherwise
/// running `cargo test` from the workspace root leaks the workspace's
/// top-level README/LICENSE/CHANGELOG into per-crate archives.
#[test]
fn test_resolve_default_extra_files_does_not_leak_cwd() {
    let tmp = TempDir::new().unwrap();
    // crate_dir intentionally has NO LICENSE/README/CHANGELOG.
    let crate_dir = tmp.path().join("empty_crate");
    fs::create_dir(&crate_dir).unwrap();

    let results = resolve_default_extra_files(&crate_dir);
    assert!(
        results.is_empty(),
        "must not glob outside the crate dir; got: {:?}",
        results.iter().map(|r| &r.src).collect::<Vec<_>>()
    );
}

#[test]
fn test_resolve_glob_patterns() {
    let tmp = TempDir::new().unwrap();
    let license = tmp.path().join("LICENSE");
    let license_mit = tmp.path().join("LICENSE-MIT");
    let readme = tmp.path().join("README.md");
    fs::write(&license, b"license").unwrap();
    fs::write(&license_mit, b"mit license").unwrap();
    fs::write(&readme, b"readme").unwrap();

    let pattern = format!("{}/*", tmp.path().display());
    let results = resolve_glob_patterns(&[pattern]).unwrap();
    assert!(
        results.len() >= 3,
        "should match at least 3 files, got {}",
        results.len()
    );

    // Test with LICENSE* glob
    let license_pattern = format!("{}/LICENSE*", tmp.path().display());
    let results = resolve_glob_patterns(&[license_pattern]).unwrap();
    assert_eq!(results.len(), 2, "LICENSE* should match 2 files");
    assert!(results.iter().any(|p| p.file_name().unwrap() == "LICENSE"));
    assert!(
        results
            .iter()
            .any(|p| p.file_name().unwrap() == "LICENSE-MIT")
    );
}

#[test]
fn test_resolve_glob_patterns_literal() {
    let tmp = TempDir::new().unwrap();
    let license = tmp.path().join("LICENSE");
    fs::write(&license, b"license content").unwrap();

    // A literal (non-glob) path that exists should be returned
    let results = resolve_glob_patterns(&[license.to_string_lossy().to_string()]).unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0], license);

    // A literal path that does not exist should be silently skipped
    let results = resolve_glob_patterns(&["/nonexistent/file".to_string()]).unwrap();
    assert!(results.is_empty());
}

// New tests: wrap_in_directory

#[test]
fn test_wrap_in_directory_tar_gz() {
    let tmp = TempDir::new().unwrap();
    let bin_path = tmp.path().join("mybin");
    let license_path = tmp.path().join("LICENSE");
    fs::write(&bin_path, b"binary").unwrap();
    fs::write(&license_path, b"MIT").unwrap();

    let archive_path = tmp.path().join("wrapped.tar.gz");
    create_tar_gz(
        &[&bin_path, &license_path],
        &archive_path,
        None,
        Some("myapp-1.0.0"),
        None,
        None,
    )
    .unwrap();

    // Verify entries have the directory prefix
    let file = File::open(&archive_path).unwrap();
    let dec = flate2::read::GzDecoder::new(file);
    let mut tar = tar::Archive::new(dec);
    let mut names: Vec<String> = Vec::new();
    for entry in tar.entries().unwrap() {
        let entry = entry.unwrap();
        names.push(entry.path().unwrap().to_string_lossy().to_string());
    }
    names.sort();
    assert_eq!(names.len(), 2);
    assert_eq!(names[0], "myapp-1.0.0/LICENSE");
    assert_eq!(names[1], "myapp-1.0.0/mybin");
}

#[test]
fn test_wrap_in_directory_zip() {
    let tmp = TempDir::new().unwrap();
    let bin_path = tmp.path().join("mybin.exe");
    fs::write(&bin_path, b"binary").unwrap();

    let archive_path = tmp.path().join("wrapped.zip");
    create_zip(&[&bin_path], &archive_path, Some("myapp-1.0.0"), None).unwrap();

    // Verify entry has the directory prefix
    let file = File::open(&archive_path).unwrap();
    let mut zip = zip::ZipArchive::new(file).unwrap();
    assert_eq!(zip.len(), 1);
    let entry = zip.by_index(0).unwrap();
    assert_eq!(entry.name().unwrap(), "myapp-1.0.0/mybin.exe");
}

#[test]
fn test_wrap_in_directory_tar_xz() {
    let tmp = TempDir::new().unwrap();
    let bin_path = tmp.path().join("mybin");
    fs::write(&bin_path, b"binary").unwrap();

    let archive_path = tmp.path().join("wrapped.tar.xz");
    create_tar_xz(
        &[&bin_path],
        &archive_path,
        None,
        Some("myapp-1.0.0"),
        None,
        None,
    )
    .unwrap();

    // Verify entry has the directory prefix
    let file = File::open(&archive_path).unwrap();
    let dec = xz2::read::XzDecoder::new(file);
    let mut tar = tar::Archive::new(dec);
    let entries: Vec<_> = tar.entries().unwrap().collect();
    assert_eq!(entries.len(), 1);
    let entry = entries.into_iter().next().unwrap().unwrap();
    assert_eq!(entry.path().unwrap().to_str().unwrap(), "myapp-1.0.0/mybin");
}

#[test]
fn test_wrap_in_directory_tar_zst() {
    let tmp = TempDir::new().unwrap();
    let bin_path = tmp.path().join("mybin");
    fs::write(&bin_path, b"binary").unwrap();

    let archive_path = tmp.path().join("wrapped.tar.zst");
    create_tar_zst(
        &[&bin_path],
        &archive_path,
        None,
        Some("myapp-1.0.0"),
        None,
        None,
    )
    .unwrap();

    // Verify entry has the directory prefix
    let file = File::open(&archive_path).unwrap();
    let dec = zstd::Decoder::new(file).unwrap();
    let mut tar = tar::Archive::new(dec);
    let entries: Vec<_> = tar.entries().unwrap().collect();
    assert_eq!(entries.len(), 1);
    let entry = entries.into_iter().next().unwrap().unwrap();
    assert_eq!(entry.path().unwrap().to_str().unwrap(), "myapp-1.0.0/mybin");
}

// Config parsing test for wrap_in_directory

#[test]
fn test_archive_config_parses_wrap_in_directory() {
    use anodizer_core::config::Config;

    let yaml = r#"
project_name: test
crates:
  - name: myapp
    path: "."
    tag_template: "v{{ .Version }}"
    archives:
      - formats: [tar.gz]
        wrap_in_directory: "myapp-{{ .Version }}"
        files:
          - LICENSE
"#;
    let config: Config = serde_yaml_ng::from_str(yaml).unwrap();
    match &config.crates[0].archives {
        ArchivesConfig::Configs(cfgs) => {
            assert_eq!(cfgs.len(), 1);
            assert_eq!(
                cfgs[0].wrap_in_directory,
                Some(anodizer_core::config::WrapInDirectory::Name(
                    "myapp-{{ .Version }}".to_string()
                ))
            );
            assert_eq!(
                cfgs[0].formats.as_deref(),
                Some(&["tar.gz".to_string()][..])
            );
        }
        _ => panic!("expected Configs variant"),
    }
}

// Integration-style test: ArchiveStage.run

#[test]
fn archive_name_template_empty_bails_with_actionable_error() {
    // A `name_template:` that renders to an empty string would produce
    // `dist/.tar.gz` (a hidden file) which the duplicate-name detector
    // and downstream stages cannot resolve. The stage must bail with
    // an actionable hint that names the crate/target context.
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, CrateConfig};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    let bin_path = tmp.path().join("myapp");
    fs::write(&bin_path, b"fake binary").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist)
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                name_template: Some(String::new()),
                formats: Some(vec!["tar.gz".to_string()]),
                format_overrides: None,
                files: None,
                binaries: None,
                wrap_in_directory: None,
                ..Default::default()
            }]),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin_path,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: {
            let mut m = HashMap::new();
            m.insert("binary".to_string(), "myapp".to_string());
            m
        },
        size: None,
    });

    let stage = ArchiveStage;
    let err = stage
        .run(&mut ctx)
        .expect_err("empty archive name template must bail");
    let chain = format!("{err:#}");
    assert!(
        chain.contains("archive:"),
        "error must carry the archive: prefix, got: {chain}"
    );
    assert!(
        chain.contains("empty stem"),
        "error must describe the empty-stem condition, got: {chain}"
    );
    assert!(
        chain.contains("myapp"),
        "error must name the crate context, got: {chain}"
    );
    assert!(
        chain.contains("name_template") || chain.contains("snapshot"),
        "error must include an actionable hint, got: {chain}"
    );
}

#[test]
fn test_archive_stage_run() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, CrateConfig};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    // Create a fake binary
    let bin_path = tmp.path().join("myapp");
    fs::write(&bin_path, b"fake binary").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist)
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                name_template: Some(
                    "{{ .ProjectName }}-{{ .Version }}-{{ .Os }}-{{ .Arch }}".to_string(),
                ),
                formats: Some(vec!["tar.gz".to_string()]),
                format_overrides: None,
                files: None,
                binaries: None,
                wrap_in_directory: None,
                ..Default::default()
            }]),
            ..Default::default()
        }])
        .build();

    // Register a Binary artifact
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin_path.clone(),
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: {
            let mut m = HashMap::new();
            m.insert("binary".to_string(), "myapp".to_string());
            m
        },
        size: None,
    });

    let stage = ArchiveStage;
    stage.run(&mut ctx).unwrap();

    // Should have registered one Archive artifact
    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 1);
    assert!(archives[0].path.exists());
    assert!(archives[0].path.to_string_lossy().ends_with(".tar.gz"));
}

/// When `archives: []` (or omitted) is set on a crate WITH
/// builds, the stage auto-injects `ArchiveConfig::default()` so the user
/// still gets a default `tar.gz`:
/// `if len(ctx.Config.Archives) == 0 { Archives = append(Archives, Archive{}) }`.
#[test]
fn test_archive_stage_empty_archives_auto_injects_default() {
    use anodizer_core::config::{ArchivesConfig, CrateConfig};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    let bin_path = tmp.path().join("myapp");
    fs::write(&bin_path, b"fake binary").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist)
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            // Empty archives list — must auto-inject the default.
            archives: ArchivesConfig::Configs(vec![]),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin_path.clone(),
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: {
            let mut m = HashMap::new();
            m.insert("binary".to_string(), "myapp".to_string());
            m.insert("id".to_string(), "myapp".to_string());
            m
        },
        size: None,
    });

    let stage = ArchiveStage;
    stage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(
        archives.len(),
        1,
        "auto-injected default archive must produce one .tar.gz"
    );
    assert!(
        archives[0].path.to_string_lossy().ends_with(".tar.gz"),
        "auto-injected default format is tar.gz, got {}",
        archives[0].path.display()
    );
}

#[test]
fn test_archive_stage_disabled() {
    use anodizer_core::config::{ArchivesConfig, CrateConfig};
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
            archives: ArchivesConfig::Disabled,
            ..Default::default()
        }])
        .build();

    // Register a Binary artifact
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: PathBuf::from("/fake/path"),
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: Default::default(),
        size: None,
    });

    let stage = ArchiveStage;
    stage.run(&mut ctx).unwrap();

    // No archives should be registered
    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert!(archives.is_empty());
}

#[test]
fn test_archive_stage_zip_for_windows() {
    use anodizer_core::config::{
        ArchiveConfig, ArchivesConfig, Config, CrateConfig, FormatOverride,
    };
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let bin_path = tmp.path().join("myapp.exe");
    fs::write(&bin_path, b"fake windows binary").unwrap();

    let crate_cfg = CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        archives: ArchivesConfig::Configs(vec![ArchiveConfig {
            name_template: Some(
                "{{ .ProjectName }}-{{ .Version }}-{{ .Os }}-{{ .Arch }}".to_string(),
            ),
            formats: Some(vec!["tar.gz".to_string()]),
            format_overrides: Some(vec![FormatOverride {
                os: "windows".to_string(),
                formats: Some(vec!["zip".to_string()]),
            }]),
            files: None,
            binaries: None,
            wrap_in_directory: None,
            ..Default::default()
        }]),
        ..Default::default()
    };

    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = dist.clone();
    config.crates = vec![crate_cfg];

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("Tag", "v1.0.0");

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin_path.clone(),
        target: Some("x86_64-pc-windows-msvc".to_string()),
        crate_name: "myapp".to_string(),
        metadata: {
            let mut m = HashMap::new();
            m.insert("binary".to_string(), "myapp".to_string());
            m
        },
        size: None,
    });

    let stage = ArchiveStage;
    stage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 1);
    assert!(archives[0].path.to_string_lossy().ends_with(".zip"));
    assert!(archives[0].path.exists());
}

// Integration test: ArchiveStage with tar.xz format

#[test]
fn test_archive_stage_tar_xz_format() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let bin_path = tmp.path().join("myapp");
    fs::write(&bin_path, b"fake binary for xz").unwrap();

    let crate_cfg = CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        archives: ArchivesConfig::Configs(vec![ArchiveConfig {
            name_template: Some(
                "{{ .ProjectName }}-{{ .Version }}-{{ .Os }}-{{ .Arch }}".to_string(),
            ),
            formats: Some(vec!["tar.xz".to_string()]),
            format_overrides: None,
            files: None,
            binaries: None,
            wrap_in_directory: None,
            ..Default::default()
        }]),
        ..Default::default()
    };

    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = dist.clone();
    config.crates = vec![crate_cfg];

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("Tag", "v1.0.0");

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin_path.clone(),
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: {
            let mut m = HashMap::new();
            m.insert("binary".to_string(), "myapp".to_string());
            m
        },
        size: None,
    });

    let stage = ArchiveStage;
    stage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 1);
    assert!(archives[0].path.to_string_lossy().ends_with(".tar.xz"));
    assert!(archives[0].path.exists());
    assert!(fs::metadata(&archives[0].path).unwrap().len() > 0);
}

// Integration test: ArchiveStage with binary format

#[test]
fn test_archive_stage_binary_format() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let bin_path = tmp.path().join("myapp");
    fs::write(&bin_path, b"raw binary content").unwrap();

    let crate_cfg = CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        archives: ArchivesConfig::Configs(vec![ArchiveConfig {
            name_template: Some(
                "{{ .ProjectName }}-{{ .Version }}-{{ .Os }}-{{ .Arch }}".to_string(),
            ),
            formats: Some(vec!["binary".to_string()]),
            format_overrides: None,
            files: None,
            binaries: None,
            wrap_in_directory: None,
            ..Default::default()
        }]),
        ..Default::default()
    };

    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = dist.clone();
    config.crates = vec![crate_cfg];

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("Tag", "v1.0.0");

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin_path.clone(),
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: {
            let mut m = HashMap::new();
            m.insert("binary".to_string(), "myapp".to_string());
            m
        },
        size: None,
    });

    let stage = ArchiveStage;
    stage.run(&mut ctx).unwrap();

    // `format: binary` registers UploadableBinary artifacts, one per source binary
    // (binary-format handling).
    let bins = ctx.artifacts.by_kind(ArtifactKind::UploadableBinary);
    assert_eq!(bins.len(), 1);
    let name = bins[0].path.file_name().unwrap().to_str().unwrap();
    assert!(!name.contains(".tar"));
    assert!(!name.contains(".zip"));
    assert!(!name.contains(".gz"));
    assert!(bins[0].path.exists());
    assert_eq!(fs::read(&bins[0].path).unwrap(), b"raw binary content");
}

// Deep integration tests: realistic file trees, verify archive contents

/// Helper: read all entries from a tar archive into a HashMap of name -> content.
fn read_tar_entries<R: std::io::Read>(archive: tar::Archive<R>) -> HashMap<String, Vec<u8>> {
    let mut found_files = HashMap::new();
    let mut archive = archive;
    for entry in archive.entries().unwrap() {
        let mut entry = entry.unwrap();
        let name = entry.path().unwrap().to_string_lossy().to_string();
        let mut content = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut content).unwrap();
        found_files.insert(name, content);
    }
    found_files
}

/// Helper: create a realistic file tree with a binary, LICENSE, and README.
fn create_realistic_file_tree(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let bin = dir.join("myapp");
    let license = dir.join("LICENSE");
    let readme = dir.join("README.md");
    fs::write(
        &bin,
        b"\x7fELF fake binary content with some bytes: \x00\x01\x02\x03",
    )
    .unwrap();
    fs::write(
        &license,
        b"MIT License\n\nCopyright (c) 2026 Example Corp\n\nPermission is hereby granted...",
    )
    .unwrap();
    fs::write(
        &readme,
        b"# MyApp\n\nA tool for doing things.\n\n## Usage\n\n```\nmyapp --help\n```\n",
    )
    .unwrap();
    (bin, license, readme)
}

#[test]
fn test_integration_tar_gz_realistic_file_tree() {
    let tmp = TempDir::new().unwrap();
    let (bin, license, readme) = create_realistic_file_tree(tmp.path());

    let archive_path = tmp.path().join("myapp-1.0.0-linux-amd64.tar.gz");
    create_tar_gz(
        &[&bin, &license, &readme],
        &archive_path,
        None,
        None,
        None,
        None,
    )
    .unwrap();

    // Open the archive and verify all files are present with correct names
    let file = File::open(&archive_path).unwrap();
    let dec = flate2::read::GzDecoder::new(file);
    let found_files = read_tar_entries(tar::Archive::new(dec));

    assert_eq!(
        found_files.len(),
        3,
        "archive should contain exactly 3 files"
    );
    assert!(
        found_files.contains_key("myapp"),
        "should contain myapp binary"
    );
    assert!(
        found_files.contains_key("LICENSE"),
        "should contain LICENSE"
    );
    assert!(
        found_files.contains_key("README.md"),
        "should contain README.md"
    );

    // Verify file contents are preserved byte-for-byte
    assert_eq!(
        found_files["myapp"],
        b"\x7fELF fake binary content with some bytes: \x00\x01\x02\x03".to_vec(),
        "binary content should be preserved exactly"
    );
    assert!(
        found_files["LICENSE"].starts_with(b"MIT License"),
        "LICENSE content should be preserved"
    );
    assert!(
        found_files["README.md"].starts_with(b"# MyApp"),
        "README content should be preserved"
    );
}

#[test]
fn test_integration_zip_realistic_file_tree() {
    let tmp = TempDir::new().unwrap();
    let (bin, license, readme) = create_realistic_file_tree(tmp.path());

    let archive_path = tmp.path().join("myapp-1.0.0-windows-amd64.zip");
    create_zip(&[&bin, &license, &readme], &archive_path, None, None).unwrap();

    // Open the zip and verify all files
    let file = File::open(&archive_path).unwrap();
    let mut zip = zip::ZipArchive::new(file).unwrap();

    assert_eq!(zip.len(), 3, "zip should contain exactly 3 files");

    let mut found_names: Vec<String> = Vec::new();
    for i in 0..zip.len() {
        let entry = zip.by_index(i).unwrap();
        found_names.push(entry.name().unwrap().into_owned());
    }
    found_names.sort();
    assert_eq!(found_names, vec!["LICENSE", "README.md", "myapp"]);

    // Verify binary content is preserved
    {
        let mut bin_entry = zip.by_name("myapp").unwrap();
        let mut bin_content = Vec::new();
        std::io::Read::read_to_end(&mut bin_entry, &mut bin_content).unwrap();
        assert_eq!(
            bin_content,
            b"\x7fELF fake binary content with some bytes: \x00\x01\x02\x03".to_vec(),
            "binary content in zip should be preserved exactly"
        );
    }

    // Verify LICENSE content is preserved
    {
        let mut lic_entry = zip.by_name("LICENSE").unwrap();
        let mut lic_content = Vec::new();
        std::io::Read::read_to_end(&mut lic_entry, &mut lic_content).unwrap();
        assert!(lic_content.starts_with(b"MIT License"));
    }
}

#[test]
fn test_integration_tar_xz_realistic_file_tree() {
    let tmp = TempDir::new().unwrap();
    let (bin, license, readme) = create_realistic_file_tree(tmp.path());

    let archive_path = tmp.path().join("myapp-1.0.0-linux-amd64.tar.xz");
    create_tar_xz(
        &[&bin, &license, &readme],
        &archive_path,
        None,
        None,
        None,
        None,
    )
    .unwrap();

    // Open the archive and verify all files
    let file = File::open(&archive_path).unwrap();
    let dec = xz2::read::XzDecoder::new(file);
    let found_files = read_tar_entries(tar::Archive::new(dec));

    assert_eq!(
        found_files.len(),
        3,
        "tar.xz should contain exactly 3 files"
    );
    assert!(found_files.contains_key("myapp"));
    assert!(found_files.contains_key("LICENSE"));
    assert!(found_files.contains_key("README.md"));

    // Verify binary content
    assert_eq!(
        found_files["myapp"],
        b"\x7fELF fake binary content with some bytes: \x00\x01\x02\x03".to_vec(),
        "binary content in tar.xz should be preserved exactly"
    );

    // Verify text content
    let readme_str = String::from_utf8(found_files["README.md"].clone()).unwrap();
    assert!(
        readme_str.contains("## Usage"),
        "README structure should be intact"
    );
    assert!(
        readme_str.contains("myapp --help"),
        "README content should be preserved"
    );
}

#[test]
fn test_integration_tar_gz_with_wrap_dir_contents_verified() {
    let tmp = TempDir::new().unwrap();
    let (bin, license, readme) = create_realistic_file_tree(tmp.path());

    let archive_path = tmp.path().join("myapp-1.0.0.tar.gz");
    create_tar_gz(
        &[&bin, &license, &readme],
        &archive_path,
        None,
        Some("myapp-1.0.0"),
        None,
        None,
    )
    .unwrap();

    let file = File::open(&archive_path).unwrap();
    let dec = flate2::read::GzDecoder::new(file);
    let found_files = read_tar_entries(tar::Archive::new(dec));

    // All entries should be prefixed with wrap directory
    assert_eq!(found_files.len(), 3);
    assert!(found_files.contains_key("myapp-1.0.0/myapp"));
    assert!(found_files.contains_key("myapp-1.0.0/LICENSE"));
    assert!(found_files.contains_key("myapp-1.0.0/README.md"));

    // Contents still preserved after wrapping
    assert_eq!(
        found_files["myapp-1.0.0/myapp"],
        b"\x7fELF fake binary content with some bytes: \x00\x01\x02\x03".to_vec()
    );
}

// Integration test: tar.zst with realistic file tree

#[test]
fn test_integration_tar_zst_realistic_file_tree() {
    let tmp = TempDir::new().unwrap();
    let (bin, license, readme) = create_realistic_file_tree(tmp.path());

    let archive_path = tmp.path().join("myapp-1.0.0-linux-amd64.tar.zst");
    create_tar_zst(
        &[&bin, &license, &readme],
        &archive_path,
        None,
        None,
        None,
        None,
    )
    .unwrap();

    // Open the archive and verify all files
    let file = File::open(&archive_path).unwrap();
    let dec = zstd::Decoder::new(file).unwrap();
    let found_files = read_tar_entries(tar::Archive::new(dec));

    assert_eq!(
        found_files.len(),
        3,
        "tar.zst should contain exactly 3 files"
    );
    assert!(
        found_files.contains_key("myapp"),
        "should contain myapp binary"
    );
    assert!(
        found_files.contains_key("LICENSE"),
        "should contain LICENSE"
    );
    assert!(
        found_files.contains_key("README.md"),
        "should contain README.md"
    );

    // Verify binary content is preserved byte-for-byte
    assert_eq!(
        found_files["myapp"],
        b"\x7fELF fake binary content with some bytes: \x00\x01\x02\x03".to_vec(),
        "binary content in tar.zst should be preserved exactly"
    );

    // Verify text content
    assert!(
        found_files["LICENSE"].starts_with(b"MIT License"),
        "LICENSE content should be preserved"
    );
    let readme_str = String::from_utf8(found_files["README.md"].clone()).unwrap();
    assert!(
        readme_str.contains("## Usage"),
        "README structure should be intact"
    );
    assert!(
        readme_str.contains("myapp --help"),
        "README content should be preserved"
    );
}

// TestContextBuilder integration test: verify stage-scoped vars

#[test]
fn test_archive_stage_scoped_vars_not_preset() {
    use anodizer_core::test_helpers::TestContextBuilder;

    let ctx = TestContextBuilder::new()
        .project_name("archive-test")
        .tag("v1.0.0")
        .build();

    // Os and Arch are stage-scoped — they should NOT be set by the builder.
    // The archive stage sets them per-target during execution.
    assert_eq!(ctx.template_vars().get("Os"), None);
    assert_eq!(ctx.template_vars().get("Arch"), None);

    // But project-level vars should be present
    assert_eq!(
        ctx.template_vars().get("ProjectName"),
        Some(&"archive-test".to_string())
    );
    assert_eq!(
        ctx.template_vars().get("Version"),
        Some(&"1.0.0".to_string())
    );
}

// Additional behavior tests — config fields actually do things

#[test]
fn test_format_for_target_multiple_overrides() {
    // Multiple OS overrides: windows->zip AND darwin->tar.gz
    let overrides = vec![
        FormatOverride {
            os: "windows".to_string(),
            formats: Some(vec!["zip".to_string()]),
        },
        FormatOverride {
            os: "darwin".to_string(),
            formats: Some(vec!["tar.gz".to_string()]),
        },
    ];
    // Default is tar.xz but windows should get zip
    assert_eq!(
        format_for_target("x86_64-pc-windows-msvc", "tar.xz", &overrides),
        "zip"
    );
    // darwin should get tar.gz
    assert_eq!(
        format_for_target("aarch64-apple-darwin", "tar.xz", &overrides),
        "tar.gz"
    );
    // Linux falls through to default
    assert_eq!(
        format_for_target("x86_64-unknown-linux-gnu", "tar.xz", &overrides),
        "tar.xz"
    );
}

#[test]
fn test_archive_stage_multiple_binaries_per_archive() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    // Create two fake binaries for the same target
    let bin1 = tmp.path().join("myapp");
    let bin2 = tmp.path().join("myhelper");
    fs::write(&bin1, b"binary 1").unwrap();
    fs::write(&bin2, b"binary 2").unwrap();

    let crate_cfg = CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        archives: ArchivesConfig::Configs(vec![ArchiveConfig {
            name_template: Some(
                "{{ .ProjectName }}-{{ .Version }}-{{ .Os }}-{{ .Arch }}".to_string(),
            ),
            formats: Some(vec!["tar.gz".to_string()]),
            format_overrides: None,
            files: None,
            binaries: None, // Include all binaries
            wrap_in_directory: None,
            ..Default::default()
        }]),
        ..Default::default()
    };

    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = dist.clone();
    config.crates = vec![crate_cfg];

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("Tag", "v1.0.0");

    // Register two binary artifacts for the same target
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin1.clone(),
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: {
            let mut m = HashMap::new();
            m.insert("binary".to_string(), "myapp".to_string());
            m
        },
        size: None,
    });
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin2.clone(),
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: {
            let mut m = HashMap::new();
            m.insert("binary".to_string(), "myhelper".to_string());
            m
        },
        size: None,
    });

    // Set project_root to the test tmp dir so default-extra-files glob
    // (LICENSE/README/CHANGELOG) doesn't pick up the workspace's own
    // files when `cargo test` runs from /opt/repos/anodizer.
    ctx.options.project_root = Some(tmp.path().to_path_buf());

    let stage = ArchiveStage;
    stage.run(&mut ctx).unwrap();

    // Should create one archive containing both binaries
    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 1);
    assert!(archives[0].path.exists());

    // Verify both binaries are in the archive
    let file = File::open(&archives[0].path).unwrap();
    let dec = flate2::read::GzDecoder::new(file);
    let found_files = read_tar_entries(tar::Archive::new(dec));
    let names: Vec<&String> = found_files.keys().collect();
    assert_eq!(
        found_files.len(),
        2,
        "archive should contain both binaries; got: {names:?}"
    );
    assert!(found_files.contains_key("myapp"));
    assert!(found_files.contains_key("myhelper"));
}

#[test]
fn test_archive_stage_default_config_inheritance() {
    use anodizer_core::config::{
        ArchiveConfig, ArchivesConfig, Config, CrateConfig, Defaults, FormatOverride,
    };
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let bin = tmp.path().join("myapp.exe");
    fs::write(&bin, b"fake windows binary").unwrap();

    let crate_cfg = CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        // Use default archive config (no format_overrides set) — should inherit global
        archives: ArchivesConfig::Configs(vec![ArchiveConfig::default()]),
        ..Default::default()
    };

    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = dist.clone();
    config.crates = vec![crate_cfg];
    // Global defaults: format_overrides windows -> zip
    config.defaults = Some(Defaults {
        archives: Some(ArchiveConfig {
            formats: Some(vec!["tar.gz".to_string()]),
            format_overrides: Some(vec![FormatOverride {
                os: "windows".to_string(),
                formats: Some(vec!["zip".to_string()]),
            }]),
            ..Default::default()
        }),
        ..Default::default()
    });

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("Tag", "v1.0.0");

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin.clone(),
        target: Some("x86_64-pc-windows-msvc".to_string()),
        crate_name: "myapp".to_string(),
        metadata: {
            let mut m = HashMap::new();
            m.insert("binary".to_string(), "myapp".to_string());
            m
        },
        size: None,
    });

    let stage = ArchiveStage;
    stage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 1);
    // Should have inherited global format_override: windows -> zip
    assert!(
        archives[0].path.to_string_lossy().ends_with(".zip"),
        "windows archive should use zip from global defaults, got: {}",
        archives[0].path.display()
    );
}

#[test]
fn test_archive_stage_name_template_renders_all_variables() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let bin = tmp.path().join("myapp");
    fs::write(&bin, b"fake binary").unwrap();

    let crate_cfg = CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        archives: ArchivesConfig::Configs(vec![ArchiveConfig {
            name_template: Some(
                "{{ .ProjectName }}_{{ .Version }}_{{ .Os }}_{{ .Arch }}".to_string(),
            ),
            formats: Some(vec!["tar.gz".to_string()]),
            format_overrides: None,
            files: None,
            binaries: None,
            wrap_in_directory: None,
            ..Default::default()
        }]),
        ..Default::default()
    };

    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = dist.clone();
    config.crates = vec![crate_cfg];

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "2.5.0");
    ctx.template_vars_mut().set("Tag", "v2.5.0");

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin.clone(),
        target: Some("aarch64-apple-darwin".to_string()),
        crate_name: "myapp".to_string(),
        metadata: {
            let mut m = HashMap::new();
            m.insert("binary".to_string(), "myapp".to_string());
            m
        },
        size: None,
    });

    let stage = ArchiveStage;
    stage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 1);

    let name = archives[0].path.file_name().unwrap().to_str().unwrap();
    assert_eq!(name, "myapp_2.5.0_darwin_arm64.tar.gz");
}

#[test]
fn test_archive_stage_files_included_alongside_binaries() {
    use anodizer_core::config::{
        ArchiveConfig, ArchiveFileSpec, ArchivesConfig, Config, CrateConfig,
    };
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let bin = tmp.path().join("myapp");
    let license = tmp.path().join("LICENSE");
    let readme = tmp.path().join("README.md");
    fs::write(&bin, b"binary content").unwrap();
    fs::write(&license, b"MIT License").unwrap();
    fs::write(&readme, b"# MyApp").unwrap();

    let license_pattern = tmp.path().join("LICENSE").to_string_lossy().to_string();
    let readme_pattern = tmp.path().join("README.md").to_string_lossy().to_string();

    let crate_cfg = CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        archives: ArchivesConfig::Configs(vec![ArchiveConfig {
            name_template: Some("myapp-1.0.0-linux-amd64".to_string()),
            formats: Some(vec!["tar.gz".to_string()]),
            format_overrides: None,
            files: Some(vec![
                ArchiveFileSpec::Glob(license_pattern),
                ArchiveFileSpec::Glob(readme_pattern),
            ]),
            binaries: None,
            wrap_in_directory: None,
            ..Default::default()
        }]),
        ..Default::default()
    };

    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = dist.clone();
    config.crates = vec![crate_cfg];

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("Tag", "v1.0.0");

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin.clone(),
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: {
            let mut m = HashMap::new();
            m.insert("binary".to_string(), "myapp".to_string());
            m
        },
        size: None,
    });

    let stage = ArchiveStage;
    stage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 1);

    // Verify all 3 files are in the archive
    let file = File::open(&archives[0].path).unwrap();
    let dec = flate2::read::GzDecoder::new(file);
    let found_files = read_tar_entries(tar::Archive::new(dec));
    assert_eq!(
        found_files.len(),
        3,
        "archive should contain binary + 2 extra files"
    );
    assert!(found_files.contains_key("myapp"));
    assert!(found_files.contains_key("LICENSE"));
    assert!(found_files.contains_key("README.md"));
}

#[test]
fn test_archive_registers_correct_metadata() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let bin = tmp.path().join("myapp");
    fs::write(&bin, b"binary").unwrap();

    let crate_cfg = CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        archives: ArchivesConfig::Configs(vec![ArchiveConfig {
            formats: Some(vec!["zip".to_string()]),
            ..Default::default()
        }]),
        ..Default::default()
    };

    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = dist;
    config.crates = vec![crate_cfg];

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("Tag", "v1.0.0");

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin,
        target: Some("x86_64-pc-windows-msvc".to_string()),
        crate_name: "myapp".to_string(),
        metadata: {
            let mut m = HashMap::new();
            m.insert("binary".to_string(), "myapp".to_string());
            m
        },
        size: None,
    });

    ArchiveStage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 1);
    // Verify the artifact metadata contains format and name
    assert_eq!(archives[0].metadata.get("format"), Some(&"zip".to_string()));
    assert!(archives[0].metadata.contains_key("name"));
    // Verify it's registered as an Archive artifact for the right crate
    assert_eq!(archives[0].crate_name, "myapp");
    assert_eq!(archives[0].kind, ArtifactKind::Archive);
    // Target should be preserved
    assert_eq!(
        archives[0].target.as_deref(),
        Some("x86_64-pc-windows-msvc")
    );
}

#[test]
fn test_archive_stage_wrap_in_directory_renders_template() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let bin = tmp.path().join("myapp");
    fs::write(&bin, b"binary").unwrap();

    let crate_cfg = CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        archives: ArchivesConfig::Configs(vec![ArchiveConfig {
            name_template: Some("myapp-linux-amd64".to_string()),
            formats: Some(vec!["tar.gz".to_string()]),
            wrap_in_directory: Some(anodizer_core::config::WrapInDirectory::Name(
                "{{ .ProjectName }}-{{ .Version }}".to_string(),
            )),
            files: None,
            format_overrides: None,
            binaries: None,
            ..Default::default()
        }]),
        ..Default::default()
    };

    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = dist;
    config.crates = vec![crate_cfg];

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "3.0.0");
    ctx.template_vars_mut().set("Tag", "v3.0.0");

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: {
            let mut m = HashMap::new();
            m.insert("binary".to_string(), "myapp".to_string());
            m
        },
        size: None,
    });

    ArchiveStage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 1);

    // Verify that the wrap directory was rendered from the template
    let file = File::open(&archives[0].path).unwrap();
    let dec = flate2::read::GzDecoder::new(file);
    let found = read_tar_entries(tar::Archive::new(dec));
    assert!(
        found.contains_key("myapp-3.0.0/myapp"),
        "wrap directory should use rendered template, got keys: {:?}",
        found.keys().collect::<Vec<_>>()
    );
}

// Error path tests: missing binary / archive failures

#[test]
fn test_missing_binary_artifact_errors_with_path() {
    use anodizer_core::config::{ArchiveConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = dist;
    config.crates = vec![CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        archives: anodizer_core::config::ArchivesConfig::Configs(vec![ArchiveConfig::default()]),
        ..Default::default()
    }];

    let mut ctx = Context::new(
        config,
        ContextOptions {
            dry_run: false,
            ..Default::default()
        },
    );
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("ProjectName", "myapp");

    // Register a binary artifact that doesn't exist on disk
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: PathBuf::from("/nonexistent/path/to/myapp"),
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: {
            let mut m = std::collections::HashMap::new();
            m.insert("binary".to_string(), "myapp".to_string());
            m
        },
        size: None,
    });

    let result = ArchiveStage.run(&mut ctx);
    assert!(result.is_err(), "archive with missing binary should fail");
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("binary artifact missing") || err.contains("/nonexistent/path/to/myapp"),
        "error should mention the missing binary path, got: {err}"
    );
}

#[test]
fn test_empty_file_list_creates_empty_tar_gz() {
    let tmp = TempDir::new().unwrap();
    let archive_path = tmp.path().join("empty.tar.gz");

    // Create an archive with empty file list
    let result = create_tar_gz(&[], &archive_path, None, None, None, None);
    assert!(
        result.is_ok(),
        "creating archive with empty file list should succeed"
    );
    assert!(archive_path.exists(), "archive file should be created");
}

#[test]
fn test_empty_file_list_creates_empty_zip() {
    let tmp = TempDir::new().unwrap();
    let archive_path = tmp.path().join("empty.zip");

    let result = create_zip(&[], &archive_path, None, None);
    assert!(
        result.is_ok(),
        "creating zip with empty file list should succeed"
    );
    assert!(archive_path.exists(), "zip file should be created");
}

#[test]
fn test_copy_binary_source_missing_errors_with_path() {
    let tmp = TempDir::new().unwrap();
    let missing = tmp.path().join("does-not-exist");
    let output = tmp.path().join("output");

    let result = copy_binary(&missing, &output);
    assert!(
        result.is_err(),
        "copy_binary with missing source should fail"
    );
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("does not exist") || err.contains("does-not-exist"),
        "error should mention the missing file, got: {err}"
    );
}

#[test]
fn test_archive_unsupported_format_returns_error() {
    // Unknown archive formats should produce a clear error.
    use anodizer_core::config::{ArchiveConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    fs::create_dir_all(&dist).unwrap();

    let bin_path = tmp.path().join("mybin");
    fs::write(&bin_path, b"fake binary").unwrap();

    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = dist;
    config.crates = vec![CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        archives: anodizer_core::config::ArchivesConfig::Configs(vec![ArchiveConfig {
            formats: Some(vec!["unsupported_format".to_string()]),
            ..Default::default()
        }]),
        ..Default::default()
    }];

    let mut ctx = Context::new(
        config,
        ContextOptions {
            dry_run: false,
            ..Default::default()
        },
    );
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("ProjectName", "myapp");

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin_path,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: {
            let mut m = std::collections::HashMap::new();
            m.insert("binary".to_string(), "mybin".to_string());
            m
        },
        size: None,
    });

    let result = ArchiveStage.run(&mut ctx);
    assert!(result.is_err(), "unsupported format should return an error");
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("unsupported archive format"),
        "error should mention 'unsupported archive format', got: {err}"
    );
}

// Reproducible archive mtime tests

#[test]
fn test_create_tar_gz_with_fixed_mtime() {
    let tmp = TempDir::new().unwrap();
    let bin_path = tmp.path().join("mybin");
    fs::write(&bin_path, b"binary content").unwrap();

    let archive_path = tmp.path().join("mybin-reproducible.tar.gz");
    let fixed_mtime: u64 = 1_700_000_000;
    create_tar_gz(
        &[&bin_path],
        &archive_path,
        None,
        None,
        Some(fixed_mtime),
        None,
    )
    .unwrap();

    assert!(archive_path.exists());

    // Verify the stored mtime matches the fixed timestamp
    let file = File::open(&archive_path).unwrap();
    let dec = flate2::read::GzDecoder::new(file);
    let mut tar = tar::Archive::new(dec);
    let mut entries = tar.entries().unwrap();
    let entry = entries.next().unwrap().unwrap();
    assert_eq!(
        entry.header().mtime().unwrap(),
        fixed_mtime,
        "tar.gz entry mtime should match SOURCE_DATE_EPOCH"
    );
}

#[test]
fn test_create_tar_xz_with_fixed_mtime() {
    let tmp = TempDir::new().unwrap();
    let bin_path = tmp.path().join("mybin");
    fs::write(&bin_path, b"binary content").unwrap();

    let archive_path = tmp.path().join("mybin-reproducible.tar.xz");
    let fixed_mtime: u64 = 1_700_000_000;
    create_tar_xz(
        &[&bin_path],
        &archive_path,
        None,
        None,
        Some(fixed_mtime),
        None,
    )
    .unwrap();

    assert!(archive_path.exists());

    let file = File::open(&archive_path).unwrap();
    let dec = xz2::read::XzDecoder::new(file);
    let mut tar = tar::Archive::new(dec);
    let mut entries = tar.entries().unwrap();
    let entry = entries.next().unwrap().unwrap();
    assert_eq!(
        entry.header().mtime().unwrap(),
        fixed_mtime,
        "tar.xz entry mtime should match SOURCE_DATE_EPOCH"
    );
}

#[test]
fn test_create_tar_zst_with_fixed_mtime() {
    let tmp = TempDir::new().unwrap();
    let bin_path = tmp.path().join("mybin");
    fs::write(&bin_path, b"binary content").unwrap();

    let archive_path = tmp.path().join("mybin-reproducible.tar.zst");
    let fixed_mtime: u64 = 1_700_000_000;
    create_tar_zst(
        &[&bin_path],
        &archive_path,
        None,
        None,
        Some(fixed_mtime),
        None,
    )
    .unwrap();

    assert!(archive_path.exists());

    let file = File::open(&archive_path).unwrap();
    let dec = zstd::Decoder::new(file).unwrap();
    let mut tar = tar::Archive::new(dec);
    let mut entries = tar.entries().unwrap();
    let entry = entries.next().unwrap().unwrap();
    assert_eq!(
        entry.header().mtime().unwrap(),
        fixed_mtime,
        "tar.zst entry mtime should match SOURCE_DATE_EPOCH"
    );
}

#[test]
fn test_reproducible_archive_is_deterministic() {
    // Two archives created with the same content and fixed mtime must be byte-identical
    let tmp = TempDir::new().unwrap();
    let bin_path = tmp.path().join("mybin");
    fs::write(&bin_path, b"deterministic binary content").unwrap();

    let fixed_mtime: u64 = 1_700_000_000;
    let archive1 = tmp.path().join("archive1.tar.gz");
    let archive2 = tmp.path().join("archive2.tar.gz");

    create_tar_gz(&[&bin_path], &archive1, None, None, Some(fixed_mtime), None).unwrap();
    create_tar_gz(&[&bin_path], &archive2, None, None, Some(fixed_mtime), None).unwrap();

    let bytes1 = fs::read(&archive1).unwrap();
    let bytes2 = fs::read(&archive2).unwrap();
    assert_eq!(
        bytes1, bytes2,
        "archives with same content and fixed mtime should be byte-identical"
    );
}

// ids filtering tests

#[test]
fn test_archive_ids_filter_only_matching_builds() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, CrateConfig};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    // Create two fake binaries: one with id "linux-build", one with id "windows-build"
    let linux_bin = tmp.path().join("myapp-linux");
    let windows_bin = tmp.path().join("myapp-windows");
    fs::write(&linux_bin, b"linux binary").unwrap();
    fs::write(&windows_bin, b"windows binary").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                formats: Some(vec!["tar.gz".to_string()]),
                ids: Some(vec!["linux-build".to_string()]),
                ..Default::default()
            }]),
            ..Default::default()
        }])
        .build();

    // Register binaries with different build IDs
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: linux_bin,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: HashMap::from([
            ("binary".to_string(), "myapp".to_string()),
            ("id".to_string(), "linux-build".to_string()),
        ]),
        size: None,
    });
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: windows_bin,
        target: Some("x86_64-pc-windows-msvc".to_string()),
        crate_name: "myapp".to_string(),
        metadata: HashMap::from([
            ("binary".to_string(), "myapp".to_string()),
            ("id".to_string(), "windows-build".to_string()),
        ]),
        size: None,
    });

    let stage = ArchiveStage;
    stage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(
        archives.len(),
        1,
        "only one archive should be created (linux-build only)"
    );
    assert!(
        archives[0].target.as_deref().unwrap().contains("linux"),
        "archive should be for the linux target"
    );
}

#[test]
fn test_archive_ids_filter_excludes_all_when_no_match() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, CrateConfig};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let bin_path = tmp.path().join("myapp");
    fs::write(&bin_path, b"binary").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist)
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                formats: Some(vec!["tar.gz".to_string()]),
                ids: Some(vec!["nonexistent-id".to_string()]),
                ..Default::default()
            }]),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin_path,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: HashMap::from([
            ("binary".to_string(), "myapp".to_string()),
            ("id".to_string(), "some-other-id".to_string()),
        ]),
        size: None,
    });

    let stage = ArchiveStage;
    stage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert!(
        archives.is_empty(),
        "no archives should be created when ids filter matches nothing"
    );
}

#[test]
fn test_archive_ids_filter_none_includes_all() {
    // When ids is None, all binaries should be included (backward compat)
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, CrateConfig};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let linux_bin = tmp.path().join("myapp-linux");
    let win_bin = tmp.path().join("myapp-win");
    fs::write(&linux_bin, b"linux binary").unwrap();
    fs::write(&win_bin, b"windows binary").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist)
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                formats: Some(vec!["tar.gz".to_string()]),
                // ids is None (default) — all binaries should be included
                ..Default::default()
            }]),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: linux_bin,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: HashMap::from([
            ("binary".to_string(), "myapp".to_string()),
            ("id".to_string(), "linux-build".to_string()),
        ]),
        size: None,
    });
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: win_bin,
        target: Some("x86_64-pc-windows-msvc".to_string()),
        crate_name: "myapp".to_string(),
        metadata: HashMap::from([
            ("binary".to_string(), "myapp".to_string()),
            ("id".to_string(), "windows-build".to_string()),
        ]),
        size: None,
    });

    let stage = ArchiveStage;
    stage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(
        archives.len(),
        2,
        "both targets should produce archives when ids is None"
    );
}

// id metadata tests

#[test]
fn test_archive_id_metadata_propagated() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, CrateConfig};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let bin_path = tmp.path().join("myapp");
    fs::write(&bin_path, b"binary").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist)
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                id: Some("linux-archive".to_string()),
                formats: Some(vec!["tar.gz".to_string()]),
                ..Default::default()
            }]),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin_path,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: HashMap::from([("binary".to_string(), "myapp".to_string())]),
        size: None,
    });

    let stage = ArchiveStage;
    stage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 1);
    assert_eq!(
        archives[0].metadata.get("id"),
        Some(&"linux-archive".to_string()),
        "archive artifact should have the config id in metadata"
    );
}

#[test]
fn test_archive_id_metadata_absent_when_not_set() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, CrateConfig};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let bin_path = tmp.path().join("myapp");
    fs::write(&bin_path, b"binary").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist)
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                // id is None (default)
                formats: Some(vec!["tar.gz".to_string()]),
                ..Default::default()
            }]),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin_path,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: HashMap::from([("binary".to_string(), "myapp".to_string())]),
        size: None,
    });

    let stage = ArchiveStage;
    stage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 1);
    // The archive ID defaults to "default" when empty so
    // downstream `ids:` filters can match unlabeled archives. The
    // metadata reflects that effective id.
    assert_eq!(
        archives[0].metadata.get("id").map(String::as_str),
        Some("default"),
        "archive artifact metadata id should default to \"default\" when config id is None"
    );
}

// formats (plural) tests

#[test]
fn test_archive_formats_plural_produces_multiple_archives() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, CrateConfig};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let bin_path = tmp.path().join("myapp");
    fs::write(&bin_path, b"binary content").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist)
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                formats: Some(vec!["tar.gz".to_string(), "zip".to_string()]),
                ..Default::default()
            }]),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin_path,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: HashMap::from([("binary".to_string(), "myapp".to_string())]),
        size: None,
    });

    let stage = ArchiveStage;
    stage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(
        archives.len(),
        2,
        "should produce one archive per format in formats list"
    );

    let mut formats: Vec<String> = archives
        .iter()
        .map(|a| a.metadata.get("format").unwrap().clone())
        .collect();
    formats.sort();
    assert_eq!(formats, vec!["tar.gz", "zip"]);

    // Both archives should exist on disk
    for a in &archives {
        assert!(
            a.path.exists(),
            "archive should exist: {}",
            a.path.display()
        );
    }

    // Verify file extensions
    let paths: Vec<String> = archives
        .iter()
        .map(|a| a.path.to_string_lossy().to_string())
        .collect();
    assert!(
        paths.iter().any(|p| p.ends_with(".tar.gz")),
        "should have a tar.gz archive"
    );
    assert!(
        paths.iter().any(|p| p.ends_with(".zip")),
        "should have a zip archive"
    );
}

#[test]
fn test_archive_formats_plural_ignores_singular_format() {
    // When formats (plural) is set, singular format should be ignored
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, CrateConfig};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let bin_path = tmp.path().join("myapp");
    fs::write(&bin_path, b"binary content").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist)
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                formats: Some(vec!["tar.gz".to_string(), "zip".to_string()]),
                ..Default::default()
            }]),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin_path,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: HashMap::from([("binary".to_string(), "myapp".to_string())]),
        size: None,
    });

    let stage = ArchiveStage;
    stage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 2);

    let mut formats: Vec<String> = archives
        .iter()
        .map(|a| a.metadata.get("format").unwrap().clone())
        .collect();
    formats.sort();
    assert_eq!(
        formats,
        vec!["tar.gz", "zip"],
        "should use formats (plural), not singular format"
    );
}

// Uncompressed tar archive

#[test]
fn test_create_tar_uncompressed() {
    let tmp = TempDir::new().unwrap();
    let bin_path = tmp.path().join("mybin");
    fs::write(&bin_path, b"binary content for tar").unwrap();

    let archive_path = tmp.path().join("mybin.tar");
    create_tar(&[&bin_path], &archive_path, None, None, None, None).unwrap();

    assert!(archive_path.exists());
    let len = fs::metadata(&archive_path).unwrap().len();
    assert!(len > 0, "uncompressed tar archive should not be empty");

    // The tar must read directly (no decompression needed)
    let file = File::open(&archive_path).unwrap();
    let mut tar = tar::Archive::new(file);
    let entries: Vec<_> = tar.entries().unwrap().collect();
    assert_eq!(entries.len(), 1);
    let entry = entries.into_iter().next().unwrap().unwrap();
    assert_eq!(entry.path().unwrap().to_str().unwrap(), "mybin");
}

// Format alias tests: tgz, txz, tzst, tar via stage

#[test]
fn test_archive_stage_tgz_alias() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let bin = tmp.path().join("myapp");
    fs::write(&bin, b"binary").unwrap();

    let crate_cfg = CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        archives: ArchivesConfig::Configs(vec![ArchiveConfig {
            formats: Some(vec!["tgz".to_string()]),
            ..Default::default()
        }]),
        ..Default::default()
    };

    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = dist;
    config.crates = vec![crate_cfg];

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("Tag", "v1.0.0");

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: HashMap::from([("binary".to_string(), "myapp".to_string())]),
        size: None,
    });

    ArchiveStage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 1);
    assert_eq!(archives[0].metadata.get("format"), Some(&"tgz".to_string()));
    assert!(archives[0].path.exists(), "tgz archive file should exist");
}

#[test]
fn test_archive_stage_txz_alias() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let bin = tmp.path().join("myapp");
    fs::write(&bin, b"binary").unwrap();

    let crate_cfg = CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        archives: ArchivesConfig::Configs(vec![ArchiveConfig {
            formats: Some(vec!["txz".to_string()]),
            ..Default::default()
        }]),
        ..Default::default()
    };

    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = dist;
    config.crates = vec![crate_cfg];

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("Tag", "v1.0.0");

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: HashMap::from([("binary".to_string(), "myapp".to_string())]),
        size: None,
    });

    ArchiveStage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 1);
    assert_eq!(archives[0].metadata.get("format"), Some(&"txz".to_string()));
    assert!(archives[0].path.exists(), "txz archive file should exist");
}

#[test]
fn test_archive_stage_tzst_alias() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let bin = tmp.path().join("myapp");
    fs::write(&bin, b"binary").unwrap();

    let crate_cfg = CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        archives: ArchivesConfig::Configs(vec![ArchiveConfig {
            formats: Some(vec!["tzst".to_string()]),
            ..Default::default()
        }]),
        ..Default::default()
    };

    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = dist;
    config.crates = vec![crate_cfg];

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("Tag", "v1.0.0");

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: HashMap::from([("binary".to_string(), "myapp".to_string())]),
        size: None,
    });

    ArchiveStage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 1);
    assert_eq!(
        archives[0].metadata.get("format"),
        Some(&"tzst".to_string())
    );
    assert!(archives[0].path.exists(), "tzst archive file should exist");
}

#[test]
fn test_archive_stage_uncompressed_tar() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let bin = tmp.path().join("myapp");
    fs::write(&bin, b"binary").unwrap();

    let crate_cfg = CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        archives: ArchivesConfig::Configs(vec![ArchiveConfig {
            formats: Some(vec!["tar".to_string()]),
            ..Default::default()
        }]),
        ..Default::default()
    };

    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = dist;
    config.crates = vec![crate_cfg];

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("Tag", "v1.0.0");

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: HashMap::from([("binary".to_string(), "myapp".to_string())]),
        size: None,
    });

    ArchiveStage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 1);
    assert_eq!(archives[0].metadata.get("format"), Some(&"tar".to_string()));
    assert!(archives[0].path.exists(), "tar archive file should exist");
}

#[test]
fn test_archive_stage_unknown_format_errors() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let bin = tmp.path().join("myapp");
    fs::write(&bin, b"binary").unwrap();

    let crate_cfg = CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        archives: ArchivesConfig::Configs(vec![ArchiveConfig {
            formats: Some(vec!["rar".to_string()]),
            ..Default::default()
        }]),
        ..Default::default()
    };

    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = dist;
    config.crates = vec![crate_cfg];

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("Tag", "v1.0.0");

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: HashMap::from([("binary".to_string(), "myapp".to_string())]),
        size: None,
    });

    let result = ArchiveStage.run(&mut ctx);
    assert!(result.is_err(), "unknown format should produce an error");
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("unsupported archive format") && err.contains("rar"),
        "error should mention the unsupported format, got: {err}"
    );
}

// Config parsing tests for parity features

#[test]
fn test_config_parse_archive_file_spec_glob() {
    use anodizer_core::config::{ArchiveFileSpec, Config};
    let yaml = r#"
project_name: test
crates:
  - name: myapp
    path: "."
    tag_template: "v{{ .Version }}"
    archives:
      - files:
          - LICENSE*
          - README.md
"#;
    let config: Config = serde_yaml_ng::from_str(yaml).unwrap();
    if let ArchivesConfig::Configs(cfgs) = &config.crates[0].archives {
        let files = cfgs[0].files.as_ref().unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0], "LICENSE*");
        assert_eq!(files[1], "README.md");
        // Verify it deserialized as Glob variant
        assert!(matches!(&files[0], ArchiveFileSpec::Glob(_)));
    } else {
        panic!("expected Configs variant");
    }
}

#[test]
fn test_config_parse_archive_file_spec_detailed() {
    use anodizer_core::config::{ArchiveFileSpec, Config};
    let yaml = r#"
project_name: test
crates:
  - name: myapp
    path: "."
    tag_template: "v{{ .Version }}"
    archives:
      - files:
          - src: "LICENSE*"
            dst: "licenses/"
            info:
              owner: root
              group: root
              mode: 0o644
          - src: "completions/*"
"#;
    let config: Config = serde_yaml_ng::from_str(yaml).unwrap();
    if let ArchivesConfig::Configs(cfgs) = &config.crates[0].archives {
        let files = cfgs[0].files.as_ref().unwrap();
        assert_eq!(files.len(), 2);
        match &files[0] {
            ArchiveFileSpec::Detailed { src, dst, info, .. } => {
                assert_eq!(src, "LICENSE*");
                assert_eq!(dst.as_deref(), Some("licenses/"));
                let info = info.as_ref().unwrap();
                assert_eq!(info.owner.as_deref(), Some("root"));
                assert_eq!(info.group.as_deref(), Some("root"));
                assert_eq!(info.mode, Some(anodizer_core::config::StringOrU32(0o644)));
            }
            _ => panic!("expected Detailed variant for first entry"),
        }
        match &files[1] {
            ArchiveFileSpec::Detailed { src, dst, info, .. } => {
                assert_eq!(src, "completions/*");
                assert!(dst.is_none());
                assert!(info.is_none());
            }
            _ => panic!("expected Detailed variant for second entry"),
        }
    } else {
        panic!("expected Configs variant");
    }
}

#[test]
fn test_config_parse_format_override_formats_plural() {
    use anodizer_core::config::Config;
    let yaml = r#"
project_name: test
crates:
  - name: myapp
    path: "."
    tag_template: "v{{ .Version }}"
    archives:
      - format_overrides:
          - os: windows
            formats:
              - zip
              - tar.gz
          - os: darwin
            formats: [tar.xz]
"#;
    let config: Config = serde_yaml_ng::from_str(yaml).unwrap();
    if let ArchivesConfig::Configs(cfgs) = &config.crates[0].archives {
        let overrides = cfgs[0].format_overrides.as_ref().unwrap();
        assert_eq!(overrides.len(), 2);
        // First override: windows with multiple formats
        assert_eq!(overrides[0].os, "windows");
        let fmts = overrides[0].formats.as_ref().unwrap();
        assert_eq!(fmts, &["zip", "tar.gz"]);
        // Second override: darwin with one format
        assert_eq!(overrides[1].os, "darwin");
        assert_eq!(
            overrides[1].formats.as_deref(),
            Some(&["tar.xz".to_string()][..])
        );
    } else {
        panic!("expected Configs variant");
    }
}

#[test]
fn test_config_parse_meta_builds_info_strip_allow() {
    use anodizer_core::config::Config;
    let yaml = r#"
project_name: test
crates:
  - name: myapp
    path: "."
    tag_template: "v{{ .Version }}"
    archives:
      - meta: true
        strip_binary_directory: true
        allow_different_binary_count: true
        builds_info:
          owner: root
          group: root
          mode: 0o755
"#;
    let config: Config = serde_yaml_ng::from_str(yaml).unwrap();
    if let ArchivesConfig::Configs(cfgs) = &config.crates[0].archives {
        assert_eq!(cfgs[0].meta, Some(true));
        assert_eq!(cfgs[0].strip_binary_directory, Some(true));
        assert_eq!(cfgs[0].allow_different_binary_count, Some(true));
        let bi = cfgs[0].builds_info.as_ref().unwrap();
        assert_eq!(bi.owner.as_deref(), Some("root"));
        assert_eq!(bi.group.as_deref(), Some("root"));
        assert_eq!(bi.mode, Some(anodizer_core::config::StringOrU32(0o755)));
    } else {
        panic!("expected Configs variant");
    }
}

#[test]
fn test_config_parse_archive_hooks() {
    use anodizer_core::config::Config;
    // Archive hooks use `before:` / `after:`.
    let yaml = r#"
project_name: test
crates:
  - name: myapp
    path: "."
    tag_template: "v{{ .Version }}"
    archives:
      - hooks:
          before:
            - echo pre-archive
          after:
            - echo post-archive
"#;
    let config: Config = serde_yaml_ng::from_str(yaml).unwrap();
    if let ArchivesConfig::Configs(cfgs) = &config.crates[0].archives {
        let hooks = cfgs[0].hooks.as_ref().unwrap();
        let before = hooks.before.as_ref().unwrap();
        assert_eq!(before.len(), 1);
        assert_eq!(before[0], "echo pre-archive");
        let after = hooks.after.as_ref().unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0], "echo post-archive");
    } else {
        panic!("expected Configs variant");
    }
}

// gz format tests

#[test]
fn test_create_gz() {
    let tmp = TempDir::new().unwrap();
    let bin_path = tmp.path().join("mybin");
    fs::write(&bin_path, b"binary content for gz").unwrap();

    let archive_path = tmp.path().join("mybin.gz");
    create_gz(&bin_path, &archive_path).unwrap();

    assert!(archive_path.exists());
    let len = fs::metadata(&archive_path).unwrap().len();
    assert!(len > 0, "gz archive should not be empty");

    // The archive must decompress back to the original content
    let compressed = fs::read(&archive_path).unwrap();
    let mut dec = flate2::read::GzDecoder::new(&compressed[..]);
    let mut decompressed = Vec::new();
    std::io::Read::read_to_end(&mut dec, &mut decompressed).unwrap();
    assert_eq!(decompressed, b"binary content for gz");
}

#[test]
fn test_create_gz_nonexistent_fails() {
    let tmp = TempDir::new().unwrap();
    let archive_path = tmp.path().join("empty.gz");
    let nonexistent = tmp.path().join("does_not_exist");
    let result = create_gz(&nonexistent, &archive_path);
    assert!(result.is_err(), "gz with nonexistent file should fail");
}

// `xz` single-file format. A top-level xz container holds exactly
// one file. The unit-level writer + the stage-level dispatch both test
// this contract.

#[test]
fn test_create_xz_single_file_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let bin_path = tmp.path().join("mybin");
    fs::write(&bin_path, b"binary content for xz").unwrap();

    let archive_path = tmp.path().join("mybin.xz");
    create_xz(&bin_path, &archive_path).unwrap();

    assert!(archive_path.exists());
    let len = fs::metadata(&archive_path).unwrap().len();
    assert!(len > 0, "xz archive should not be empty");

    // Decompress and verify the original content survives the round-trip.
    let compressed = fs::read(&archive_path).unwrap();
    let mut dec = xz2::read::XzDecoder::new(&compressed[..]);
    let mut decompressed = Vec::new();
    std::io::Read::read_to_end(&mut dec, &mut decompressed).unwrap();
    assert_eq!(decompressed, b"binary content for xz");
}

#[test]
fn test_create_xz_nonexistent_fails() {
    let tmp = TempDir::new().unwrap();
    let archive_path = tmp.path().join("empty.xz");
    let nonexistent = tmp.path().join("does_not_exist");
    let result = create_xz(&nonexistent, &archive_path);
    assert!(result.is_err(), "xz with nonexistent file should fail");
}

#[test]
fn test_archive_stage_xz_format_single_binary() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    // Crate dir is an isolated subdirectory with no LICENSE/README so
    // `resolve_default_extra_files` returns nothing and the binary is
    // the only file fed to the xz writer.
    let crate_dir = tmp.path().join("crate");
    fs::create_dir_all(&crate_dir).unwrap();
    let bin = crate_dir.join("myapp");
    fs::write(&bin, b"binary content").unwrap();

    let crate_cfg = CrateConfig {
        name: "myapp".to_string(),
        path: crate_dir.to_string_lossy().to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        archives: ArchivesConfig::Configs(vec![ArchiveConfig {
            formats: Some(vec!["xz".to_string()]),
            ..Default::default()
        }]),
        ..Default::default()
    };

    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = dist;
    config.crates = vec![crate_cfg];

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("Tag", "v1.0.0");

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: HashMap::from([("binary".to_string(), "myapp".to_string())]),
        size: None,
    });

    ArchiveStage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 1);
    assert_eq!(archives[0].metadata.get("format"), Some(&"xz".to_string()));
    assert!(archives[0].path.exists(), "xz archive file should exist");
    assert!(
        archives[0].path.to_string_lossy().ends_with(".xz"),
        "xz archive should have .xz extension"
    );
    assert!(
        !archives[0].path.to_string_lossy().ends_with(".tar.xz"),
        "single-file xz must not be confused with the tar.xz container"
    );
}

#[test]
fn test_archive_stage_xz_format_multi_file_errors() {
    use anodizer_core::config::{
        ArchiveConfig, ArchiveFileSpec, ArchivesConfig, Config, CrateConfig,
    };
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let crate_dir = tmp.path().join("crate");
    fs::create_dir_all(&crate_dir).unwrap();
    let bin = crate_dir.join("myapp");
    fs::write(&bin, b"binary content").unwrap();
    let license = tmp.path().join("LICENSE");
    fs::write(&license, b"MIT License").unwrap();
    let license_path = license.to_string_lossy().to_string();

    let crate_cfg = CrateConfig {
        name: "myapp".to_string(),
        path: crate_dir.to_string_lossy().to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        archives: ArchivesConfig::Configs(vec![ArchiveConfig {
            formats: Some(vec!["xz".to_string()]),
            // Adding an extra file forces a multi-file payload, which xz
            // (a single-file format) must reject — mirrors the upstream
            // `xz: failed to add %s, only one file can be archived in xz`
            // error from the xz writer.
            files: Some(vec![ArchiveFileSpec::Glob(license_path)]),
            ..Default::default()
        }]),
        ..Default::default()
    };

    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = dist;
    config.crates = vec![crate_cfg];

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("Tag", "v1.0.0");

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: HashMap::from([("binary".to_string(), "myapp".to_string())]),
        size: None,
    });

    let result = ArchiveStage.run(&mut ctx);
    assert!(result.is_err(), "xz with multiple files must error");
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("only one file can be archived in xz format"),
        "error must reference single-file xz contract, got: {err}"
    );
}

#[test]
fn test_archive_stage_gz_format() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let bin = tmp.path().join("myapp");
    fs::write(&bin, b"binary content").unwrap();

    let crate_cfg = CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        archives: ArchivesConfig::Configs(vec![ArchiveConfig {
            formats: Some(vec!["gz".to_string()]),
            ..Default::default()
        }]),
        ..Default::default()
    };

    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = dist;
    config.crates = vec![crate_cfg];

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("Tag", "v1.0.0");

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: HashMap::from([("binary".to_string(), "myapp".to_string())]),
        size: None,
    });

    ArchiveStage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 1);
    assert_eq!(archives[0].metadata.get("format"), Some(&"gz".to_string()));
    assert!(archives[0].path.exists(), "gz archive file should exist");
    assert!(
        archives[0].path.to_string_lossy().ends_with(".gz"),
        "gz archive should have .gz extension"
    );
}

// meta archive test

#[test]
fn test_archive_stage_meta_no_binaries() {
    use anodizer_core::config::{
        ArchiveConfig, ArchiveFileSpec, ArchivesConfig, Config, CrateConfig,
    };
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    // Create extra files but no binary
    let license = tmp.path().join("LICENSE");
    fs::write(&license, b"MIT License").unwrap();
    let license_path = license.to_string_lossy().to_string();

    let crate_cfg = CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        archives: ArchivesConfig::Configs(vec![ArchiveConfig {
            meta: Some(true),
            formats: Some(vec!["tar.gz".to_string()]),
            files: Some(vec![ArchiveFileSpec::Glob(license_path)]),
            ..Default::default()
        }]),
        ..Default::default()
    };

    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = dist;
    config.crates = vec![crate_cfg];

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("Tag", "v1.0.0");

    // No binary artifacts registered at all

    ArchiveStage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 1, "meta archive should be created");
    assert_eq!(
        archives[0].metadata.get("meta"),
        Some(&"true".to_string()),
        "should be marked as meta"
    );
    assert!(archives[0].path.exists());

    // Verify the archive only contains the LICENSE file, no binaries
    let file = File::open(&archives[0].path).unwrap();
    let dec = flate2::read::GzDecoder::new(file);
    let found = read_tar_entries(tar::Archive::new(dec));
    assert_eq!(
        found.len(),
        1,
        "meta archive should contain only the extra file"
    );
    assert!(found.contains_key("LICENSE"));
}

// format_overrides.formats plural test

#[test]
fn test_format_override_formats_plural() {
    // FormatOverride with plural formats should produce multiple formats
    let overrides = vec![FormatOverride {
        os: "windows".to_string(),
        formats: Some(vec!["zip".to_string(), "tar.gz".to_string()]),
    }];
    let result = formats_for_target("x86_64-pc-windows-msvc", "tar.xz", &overrides);
    assert_eq!(result, vec!["zip", "tar.gz"]);
}

#[test]
fn test_format_override_empty_formats_falls_back_to_default() {
    // Empty formats falls back to default_format
    let overrides = vec![FormatOverride {
        os: "windows".to_string(),
        formats: Some(vec![]),
    }];
    let result = formats_for_target("x86_64-pc-windows-msvc", "tar.xz", &overrides);
    assert_eq!(result, vec!["tar.xz"]);
}

/// The first override whose `os:` matches decides; an empty `formats:` on it
/// falls through to the entry/default format, never to a later override for
/// the same os.
#[test]
fn test_format_override_empty_formats_stops_at_the_first_match() {
    let overrides = vec![
        FormatOverride {
            os: "windows".to_string(),
            formats: Some(vec![]),
        },
        FormatOverride {
            os: "windows".to_string(),
            formats: Some(vec!["zip".to_string()]),
        },
    ];
    let result = formats_for_target("x86_64-pc-windows-msvc", "tar.xz", &overrides);
    assert_eq!(
        result,
        vec!["tar.xz"],
        "an empty formats list ends the override lookup"
    );
}

#[test]
fn test_format_override_no_match_falls_back_to_default() {
    // No matching override falls back to default_format
    let overrides = vec![FormatOverride {
        os: "linux".to_string(),
        formats: Some(vec!["tar.gz".to_string()]),
    }];
    let result = formats_for_target("x86_64-pc-windows-msvc", "zip", &overrides);
    assert_eq!(result, vec!["zip"]);
}

/// FormatOverride.os matches via prefix; the
/// `strings.HasPrefix(platform, override.Goos)`. For canonical OS names
/// the behavior is identical to `==`; the prefix relaxation kicks in for
/// any future os value that gains a sub-variant suffix.
#[test]
fn test_format_override_prefix_match() {
    let overrides = vec![FormatOverride {
        os: "lin".to_string(), // prefix of "linux"
        formats: Some(vec!["tar.gz".to_string()]),
    }];
    let result = formats_for_target("x86_64-unknown-linux-gnu", "zip", &overrides);
    assert_eq!(
        result,
        vec!["tar.gz"],
        "prefix-matching FormatOverride must apply"
    );
}

/// Negative case: a prefix that does NOT match the target's os
/// field falls through to the default (e.g., `os: "darw"` against linux).
#[test]
fn test_format_override_prefix_no_match() {
    let overrides = vec![FormatOverride {
        os: "darw".to_string(),
        formats: Some(vec!["tar.gz".to_string()]),
    }];
    let result = formats_for_target("x86_64-unknown-linux-gnu", "zip", &overrides);
    assert_eq!(
        result,
        vec!["zip"],
        "prefix mismatch must fall through to default"
    );
}

/// Empty `FormatOverride.os` is rejected as a typo guard. A user
/// who accidentally writes `os:` (yaml-empty) gets a clean fallback to the
/// default format instead of an empty-prefix match-everything override.
/// Stricter than the upstream.
#[test]
fn test_format_override_empty_os_rejected() {
    let overrides = vec![FormatOverride {
        os: String::new(),
        formats: Some(vec!["tar.gz".to_string()]),
    }];
    let result = formats_for_target("x86_64-unknown-linux-gnu", "zip", &overrides);
    assert_eq!(
        result,
        vec!["zip"],
        "empty os must NOT match every target; falls through to default"
    );
}

// allow_different_binary_count test (warning only)

#[test]
fn test_allow_different_binary_count_default_errors_on_mismatch() {
    // Errors (not warns) when binary counts differ and
    // allow_different_binary_count is false (default).
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, CrateConfig};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let linux_bin = tmp.path().join("myapp-linux");
    let win_bin1 = tmp.path().join("myapp-win1");
    let win_bin2 = tmp.path().join("myapp-win2");
    fs::write(&linux_bin, b"linux binary").unwrap();
    fs::write(&win_bin1, b"windows binary 1").unwrap();
    fs::write(&win_bin2, b"windows binary 2").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist)
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                formats: Some(vec!["tar.gz".to_string()]),
                // allow_different_binary_count is None (default false) - should error
                ..Default::default()
            }]),
            ..Default::default()
        }])
        .build();

    // Different binary counts per target
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: linux_bin,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: HashMap::from([("binary".to_string(), "myapp".to_string())]),
        size: None,
    });
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: win_bin1,
        target: Some("x86_64-pc-windows-msvc".to_string()),
        crate_name: "myapp".to_string(),
        metadata: HashMap::from([("binary".to_string(), "myapp".to_string())]),
        size: None,
    });
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: win_bin2,
        target: Some("x86_64-pc-windows-msvc".to_string()),
        crate_name: "myapp".to_string(),
        metadata: HashMap::from([("binary".to_string(), "helper".to_string())]),
        size: None,
    });

    // Should error when binary counts differ
    let result = ArchiveStage.run(&mut ctx);
    assert!(
        result.is_err(),
        "different binary counts should error, not warn"
    );
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("binary counts differ"),
        "error should mention binary count mismatch, got: {err}"
    );
    assert!(
        err.contains("allow_different_binary_count"),
        "error should suggest the fix, got: {err}"
    );
}

/// Regression test —
/// plural `formats: ["binary"]` must exempt allow_different_binary_count
/// the same way singular `format: "binary"` does.
#[test]
fn test_binary_format_plural_exempts_different_binary_count_check() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, CrateConfig};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let linux_bin = tmp.path().join("myapp-linux");
    let win_bin1 = tmp.path().join("myapp-win1");
    let win_bin2 = tmp.path().join("myapp-win2");
    fs::write(&linux_bin, b"linux binary").unwrap();
    fs::write(&win_bin1, b"windows binary 1").unwrap();
    fs::write(&win_bin2, b"windows binary 2").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist)
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                // plural-only `formats` — the old bug would miss this
                // because the exemption checked only `format`.
                formats: Some(vec!["binary".to_string()]),
                ..Default::default()
            }]),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: linux_bin,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: HashMap::from([("binary".to_string(), "myapp".to_string())]),
        size: None,
    });
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: win_bin1,
        target: Some("x86_64-pc-windows-msvc".to_string()),
        crate_name: "myapp".to_string(),
        metadata: HashMap::from([("binary".to_string(), "myapp".to_string())]),
        size: None,
    });
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: win_bin2,
        target: Some("x86_64-pc-windows-msvc".to_string()),
        crate_name: "myapp".to_string(),
        metadata: HashMap::from([("binary".to_string(), "helper".to_string())]),
        size: None,
    });

    let result = ArchiveStage.run(&mut ctx);
    assert!(
        result.is_ok(),
        "plural `formats: [binary]` must exempt the mismatched-count \
             check (got error: {:?})",
        result.err()
    );
}

/// A `binary` format an entry reaches only through
/// `defaults.archives.format_overrides` exempts that target exactly as an
/// entry-level `formats: [binary]` does: each executable is published under
/// its own name there, so no group is packed and no count can be ambiguous.
#[test]
fn a_global_format_override_to_binary_exempts_the_binary_count_check() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, CrateConfig, Defaults};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let linux_bin = tmp.path().join("myapp-linux");
    let win_bin1 = tmp.path().join("myapp-win1");
    let win_bin2 = tmp.path().join("myapp-win2");
    fs::write(&linux_bin, b"linux binary").unwrap();
    fs::write(&win_bin1, b"windows binary 1").unwrap();
    fs::write(&win_bin2, b"windows binary 2").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist)
        .defaults(Defaults {
            archives: Some(ArchiveConfig {
                format_overrides: Some(vec![FormatOverride {
                    os: "windows".to_string(),
                    formats: Some(vec!["binary".to_string()]),
                }]),
                ..Default::default()
            }),
            ..Default::default()
        })
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            archives: ArchivesConfig::Configs(vec![ArchiveConfig::default()]),
            ..Default::default()
        }])
        .build();

    for (path, target, binary) in [
        (linux_bin, "x86_64-unknown-linux-gnu", "myapp"),
        (win_bin1, "x86_64-pc-windows-msvc", "myapp"),
        (win_bin2, "x86_64-pc-windows-msvc", "helper"),
    ] {
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Binary,
            name: String::new(),
            path,
            target: Some(target.to_string()),
            crate_name: "myapp".to_string(),
            metadata: HashMap::from([("binary".to_string(), binary.to_string())]),
            size: None,
        });
    }

    let result = ArchiveStage.run(&mut ctx);
    assert!(
        result.is_ok(),
        "a `binary` format reached through defaults.archives.format_overrides \
         must exempt the mismatched-count check (got error: {:?})",
        result.err()
    );
}

// strip_binary_directory metadata test

#[test]
fn test_strip_binary_directory_metadata() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, CrateConfig};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    let bin = tmp.path().join("myapp");
    fs::write(&bin, b"binary").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist)
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                formats: Some(vec!["tar.gz".to_string()]),
                strip_binary_directory: Some(true),
                ..Default::default()
            }]),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: HashMap::from([("binary".to_string(), "myapp".to_string())]),
        size: None,
    });

    ArchiveStage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 1);
    assert_eq!(
        archives[0].metadata.get("strip_binary_directory"),
        Some(&"true".to_string()),
    );
}

// resolve_file_specs tests

#[test]
fn test_resolve_file_specs_glob() {
    use anodizer_core::config::ArchiveFileSpec;

    let tmp = TempDir::new().unwrap();
    let license = tmp.path().join("LICENSE");
    fs::write(&license, b"MIT").unwrap();

    let specs = vec![ArchiveFileSpec::Glob(license.to_string_lossy().to_string())];
    let resolved = resolve_file_specs(&specs, false, &crate::archive_log()).unwrap();
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].src, license);
    assert!(resolved[0].dst.is_none());
    assert!(resolved[0].info.is_none());
}

#[test]
fn test_resolve_file_specs_detailed() {
    use anodizer_core::config::{ArchiveFileInfo, ArchiveFileSpec};

    let tmp = TempDir::new().unwrap();
    let license = tmp.path().join("LICENSE");
    fs::write(&license, b"MIT").unwrap();

    let specs = vec![ArchiveFileSpec::Detailed {
        src: license.to_string_lossy().to_string(),
        dst: Some("licenses/".to_string()),
        info: Some(ArchiveFileInfo {
            owner: Some("root".to_string()),
            group: Some("root".to_string()),
            mode: Some(anodizer_core::config::StringOrU32(0o644)),
            mtime: None,
        }),
        strip_parent: None,
    }];
    let resolved = resolve_file_specs(&specs, false, &crate::archive_log()).unwrap();
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].src, license);
    // With LCP logic: single file, LCP is the file path itself, so
    // prefix_dir = parent dir, rel = filename, dst = "licenses/LICENSE"
    assert_eq!(resolved[0].dst.as_deref(), Some("licenses/LICENSE"));
    let info = resolved[0].info.as_ref().unwrap();
    assert_eq!(info.owner.as_deref(), Some("root"));
    assert_eq!(info.mode, Some(anodizer_core::config::StringOrU32(0o644)));
}

#[test]
fn test_resolve_file_specs_missing_literal_strict_errors_lenient_warns() {
    use anodizer_core::config::ArchiveFileSpec;

    let tmp = TempDir::new().unwrap();
    let missing = tmp.path().join("NOTICE"); // never created
    let specs = vec![ArchiveFileSpec::Glob(missing.to_string_lossy().to_string())];

    // Lenient: a declared literal that doesn't exist warns and is dropped, but
    // resolution still succeeds (returns no entries for it).
    let lenient = resolve_file_specs(&specs, false, &crate::archive_log()).unwrap();
    assert!(lenient.is_empty());

    // Strict: the same missing declared literal is a hard error — a demanded
    // file must never silently vanish from the archive.
    let strict = resolve_file_specs(&specs, true, &crate::archive_log());
    assert!(strict.is_err());
    assert!(strict.unwrap_err().to_string().contains("does not exist"));
}

#[test]
fn test_resolve_file_specs_missing_glob_never_errors_under_strict() {
    use anodizer_core::config::ArchiveFileSpec;

    let tmp = TempDir::new().unwrap();
    // A glob pattern (contains '*') that matches nothing is legitimately
    // "no matches" — tolerated even under strict, unlike a missing literal.
    let pattern = format!("{}/*.nonexistent", tmp.path().to_string_lossy());
    let specs = vec![ArchiveFileSpec::Glob(pattern)];

    let strict = resolve_file_specs(&specs, true, &crate::archive_log()).unwrap();
    assert!(strict.is_empty());
}

// longest_common_prefix tests

#[test]
fn test_lcp_empty() {
    assert_eq!(crate::file_specs::longest_common_prefix(&[]), "");
}

#[test]
fn test_lcp_single() {
    let strs = vec!["/home/user/docs/README.md".to_string()];
    assert_eq!(
        crate::file_specs::longest_common_prefix(&strs),
        "/home/user/docs/README.md"
    );
}

#[test]
fn test_lcp_multiple_common() {
    let strs = vec![
        "/home/user/docs/README.md".to_string(),
        "/home/user/docs/guide/intro.md".to_string(),
        "/home/user/docs/guide/advanced.md".to_string(),
    ];
    assert_eq!(
        crate::file_specs::longest_common_prefix(&strs),
        "/home/user/docs/"
    );
}

#[test]
fn test_lcp_no_common_prefix() {
    let strs = vec![
        "/usr/local/bin/foo".to_string(),
        "/home/user/bar".to_string(),
    ];
    assert_eq!(crate::file_specs::longest_common_prefix(&strs), "/");
}

#[test]
fn test_lcp_identical_strings() {
    let strs = vec![
        "/home/user/file.txt".to_string(),
        "/home/user/file.txt".to_string(),
    ];
    assert_eq!(
        crate::file_specs::longest_common_prefix(&strs),
        "/home/user/file.txt"
    );
}

// resolve_file_specs with dst — directory preservation via LCP

#[test]
fn test_resolve_file_specs_dst_preserves_directory_structure() {
    use anodizer_core::config::ArchiveFileSpec;

    let tmp = TempDir::new().unwrap();
    let docs_dir = tmp.path().join("docs");
    let guide_dir = docs_dir.join("guide");
    fs::create_dir_all(&guide_dir).unwrap();
    fs::write(docs_dir.join("README.md"), b"readme").unwrap();
    fs::write(guide_dir.join("intro.md"), b"intro").unwrap();

    let glob_pattern = format!("{}/**/*.md", docs_dir.display());
    let specs = vec![ArchiveFileSpec::Detailed {
        src: glob_pattern,
        dst: Some("mydocs".to_string()),
        info: None,
        strip_parent: None,
    }];

    let mut resolved = resolve_file_specs(&specs, false, &crate::archive_log()).unwrap();
    assert_eq!(resolved.len(), 2);

    // Sort by dst for deterministic assertions
    resolved.sort_by(|a, b| a.dst.cmp(&b.dst));

    // The LCP of "/tmp/.../docs/README.md" and "/tmp/.../docs/guide/intro.md"
    // is "/tmp/.../docs/" which IS an existing directory, so prefix_dir = docs_dir.
    // Relative paths: "README.md" and "guide/intro.md"
    // Destinations: "mydocs/README.md" and "mydocs/guide/intro.md"
    assert_eq!(resolved[0].dst.as_deref(), Some("mydocs/README.md"));
    assert_eq!(resolved[1].dst.as_deref(), Some("mydocs/guide/intro.md"));
}

#[test]
fn test_resolve_file_specs_dst_with_strip_parent_ignores_lcp() {
    use anodizer_core::config::ArchiveFileSpec;

    let tmp = TempDir::new().unwrap();
    let docs_dir = tmp.path().join("docs");
    let guide_dir = docs_dir.join("guide");
    fs::create_dir_all(&guide_dir).unwrap();
    fs::write(docs_dir.join("README.md"), b"readme").unwrap();
    fs::write(guide_dir.join("intro.md"), b"intro").unwrap();

    let glob_pattern = format!("{}/**/*.md", docs_dir.display());
    let specs = vec![ArchiveFileSpec::Detailed {
        src: glob_pattern,
        dst: Some("mydocs".to_string()),
        info: None,
        strip_parent: Some(true),
    }];

    let resolved = resolve_file_specs(&specs, false, &crate::archive_log()).unwrap();
    assert_eq!(resolved.len(), 2);

    // With both dst AND strip_parent,
    // per-file dst becomes dst/basename(path). Each file gets its own
    // basename appended so they do not collide at a single dst.
    let dst_values: std::collections::HashSet<Option<String>> =
        resolved.iter().map(|r| r.dst.clone()).collect();
    assert!(dst_values.contains(&Some("mydocs/README.md".to_string())));
    assert!(dst_values.contains(&Some("mydocs/intro.md".to_string())));
    // strip_parent is collapsed into the computed dst, so the flag on the
    // resolved entry is false (caller has no more work to do).
    for r in &resolved {
        assert!(!r.strip_parent);
    }
}

#[test]
fn test_resolve_file_specs_literal_src_with_dst_preserves_filename() {
    use anodizer_core::config::ArchiveFileSpec;

    let tmp = TempDir::new().unwrap();
    let license = tmp.path().join("LICENSE");
    fs::write(&license, b"MIT License").unwrap();

    // Literal (non-glob) src with a dst directory — the LCP logic should
    // produce "licenses/LICENSE" rather than renaming the file to "licenses".
    // This is an intentional divergence from the upstream, which would rename
    // the file.
    let specs = vec![ArchiveFileSpec::Detailed {
        src: license.to_string_lossy().to_string(),
        dst: Some("licenses".to_string()),
        info: None,
        strip_parent: None,
    }];

    let resolved = resolve_file_specs(&specs, false, &crate::archive_log()).unwrap();
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].src, license);
    assert_eq!(resolved[0].dst.as_deref(), Some("licenses/LICENSE"));
}

#[test]
fn test_resolve_file_specs_dst_partial_filename_lcp_fallback() {
    use anodizer_core::config::ArchiveFileSpec;

    let tmp = TempDir::new().unwrap();
    // Two files whose names share a prefix — the LCP of their full paths
    // will be something like "/tmp/.../file_" which is NOT a directory.
    // The code should fall back to the parent directory so both files
    // appear under dst with just their filenames.
    let alpha = tmp.path().join("file_alpha.txt");
    let beta = tmp.path().join("file_beta.txt");
    fs::write(&alpha, b"alpha").unwrap();
    fs::write(&beta, b"beta").unwrap();

    let glob_pattern = format!("{}/file_*.txt", tmp.path().display());
    let specs = vec![ArchiveFileSpec::Detailed {
        src: glob_pattern,
        dst: Some("output".to_string()),
        info: None,
        strip_parent: None,
    }];

    let mut resolved = resolve_file_specs(&specs, false, &crate::archive_log()).unwrap();
    assert_eq!(resolved.len(), 2);

    // Sort for deterministic assertions
    resolved.sort_by(|a, b| a.dst.cmp(&b.dst));

    // LCP is "/tmp/.../file_" which is not a directory, so prefix_dir
    // falls back to the parent dir ("/tmp/.../"). Relative paths are
    // "file_alpha.txt" and "file_beta.txt".
    assert_eq!(resolved[0].dst.as_deref(), Some("output/file_alpha.txt"));
    assert_eq!(resolved[1].dst.as_deref(), Some("output/file_beta.txt"));
}

// builds_info: verify permissions apply to tar entries

#[test]
fn test_append_tar_entry_with_file_info_mode() {
    use anodizer_core::config::ArchiveFileInfo;

    let tmp = TempDir::new().unwrap();
    let bin_path = tmp.path().join("mybin");
    fs::write(&bin_path, b"binary content").unwrap();

    let archive_path = tmp.path().join("test.tar");
    let out_file = File::create(&archive_path).unwrap();
    let mut tar = tar::Builder::new(out_file);

    let info = ArchiveFileInfo {
        mode: Some(anodizer_core::config::StringOrU32(0o755)),
        owner: Some("deploy".to_string()),
        group: Some("staff".to_string()),
        mtime: None,
    };

    formats::append_tar_entry(&mut tar, &bin_path, Path::new("mybin"), None, Some(&info)).unwrap();
    tar.finish().unwrap();

    // Read back the archive and verify permissions
    let file = File::open(&archive_path).unwrap();
    let mut tar = tar::Archive::new(file);
    let mut entries = tar.entries().unwrap();
    let entry = entries.next().unwrap().unwrap();
    let header = entry.header();

    // Mode should be 0o755
    assert_eq!(header.mode().unwrap() & 0o777, 0o755, "mode should be 0755");
    assert_eq!(
        header.username().unwrap().unwrap(),
        "deploy",
        "owner should be 'deploy'"
    );
    assert_eq!(
        header.groupname().unwrap().unwrap(),
        "staff",
        "group should be 'staff'"
    );
}

#[test]
fn test_write_tar_entries_with_file_info() {
    use anodizer_core::config::ArchiveFileInfo;

    let tmp = TempDir::new().unwrap();
    let bin_path = tmp.path().join("mybin");
    fs::write(&bin_path, b"binary content").unwrap();

    let archive_path = tmp.path().join("test.tar");
    let out_file = File::create(&archive_path).unwrap();
    let mut tar = tar::Builder::new(out_file);

    let info = ArchiveFileInfo {
        mode: Some(anodizer_core::config::StringOrU32(0o755)),
        owner: None,
        group: None,
        mtime: None,
    };

    formats::write_tar_entries(
        &mut tar,
        &[bin_path.as_path()],
        None,
        None,
        None,
        Some(&info),
        "test",
    )
    .unwrap();
    tar.finish().unwrap();

    // Read back and verify
    let file = File::open(&archive_path).unwrap();
    let mut tar = tar::Archive::new(file);
    let mut entries = tar.entries().unwrap();
    let entry = entries.next().unwrap().unwrap();
    assert_eq!(
        entry.header().mode().unwrap() & 0o777,
        0o755,
        "write_tar_entries should apply file_info mode"
    );
}

// deduplicate_entries

#[test]
fn test_deduplicate_entries_keeps_first_skips_later() {
    let entries = vec![
        ArchiveEntry {
            src: PathBuf::from("/src/a/mybin"),
            archive_name: PathBuf::from("bin/mybin"),
            info: None,
        },
        ArchiveEntry {
            src: PathBuf::from("/src/b/mybin"),
            archive_name: PathBuf::from("bin/mybin"),
            info: None,
        },
        ArchiveEntry {
            src: PathBuf::from("LICENSE"),
            archive_name: PathBuf::from("LICENSE"),
            info: None,
        },
    ];

    let deduped = deduplicate_entries(entries);
    assert_eq!(deduped.len(), 2, "duplicate should be removed");
    assert_eq!(deduped[0].src, PathBuf::from("/src/a/mybin"));
    assert_eq!(deduped[0].archive_name, PathBuf::from("bin/mybin"));
    assert_eq!(deduped[1].archive_name, PathBuf::from("LICENSE"));
}

// sort_entries

#[test]
fn test_sort_entries_by_archive_name() {
    let entries = vec![
        ArchiveEntry {
            src: PathBuf::from("z.txt"),
            archive_name: PathBuf::from("c.txt"),
            info: None,
        },
        ArchiveEntry {
            src: PathBuf::from("a.txt"),
            archive_name: PathBuf::from("a.txt"),
            info: None,
        },
        ArchiveEntry {
            src: PathBuf::from("m.txt"),
            archive_name: PathBuf::from("b.txt"),
            info: None,
        },
    ];

    let sorted = sort_entries(entries);
    let names: Vec<String> = sorted
        .iter()
        .map(|e| e.archive_name.to_string_lossy().to_string())
        .collect();
    assert_eq!(names, vec!["a.txt", "b.txt", "c.txt"]);
}

// render_file_info

#[test]
fn test_render_file_info_templates() {
    use anodizer_core::config::ArchiveFileInfo;
    use anodizer_core::config::Config;
    use anodizer_core::context::{Context, ContextOptions};

    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.2.3");
    ctx.template_vars_mut().set("ProjectName", "myapp");

    let info = ArchiveFileInfo {
        owner: Some("{{ .ProjectName }}".to_string()),
        group: Some("staff".to_string()),
        mode: Some(anodizer_core::config::StringOrU32(0o755)),
        mtime: Some("{{ .Version }}".to_string()),
    };

    let rendered = render_file_info(&info, &ctx).unwrap();
    assert_eq!(rendered.owner.as_deref(), Some("myapp"));
    assert_eq!(rendered.group.as_deref(), Some("staff"));
    assert_eq!(
        rendered.mode,
        Some(anodizer_core::config::StringOrU32(0o755))
    ); // mode not rendered
    assert_eq!(rendered.mtime.as_deref(), Some("1.2.3"));
}

#[test]
fn test_archive_stage_binaries_filter() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let bin_a = tmp.path().join("app-a");
    let bin_b = tmp.path().join("app-b");
    fs::write(&bin_a, b"binary-a").unwrap();
    fs::write(&bin_b, b"binary-b").unwrap();

    let crate_cfg = CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        archives: ArchivesConfig::Configs(vec![ArchiveConfig {
            name_template: Some("filtered-archive".to_string()),
            formats: Some(vec!["tar.gz".to_string()]),
            binaries: Some(vec!["app-a".to_string()]),
            ..Default::default()
        }]),
        ..Default::default()
    };

    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = dist.clone();
    config.crates = vec![crate_cfg];

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("Tag", "v1.0.0");

    for (name, path) in [("app-a", &bin_a), ("app-b", &bin_b)] {
        let mut metadata = HashMap::new();
        metadata.insert("binary".to_string(), name.to_string());
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Binary,
            name: String::new(),
            path: path.clone(),
            target: Some("x86_64-unknown-linux-gnu".to_string()),
            crate_name: "myapp".to_string(),
            metadata,
            size: None,
        });
    }

    let stage = ArchiveStage;
    stage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 1);

    // Open archive and verify only app-a is inside, not app-b
    let archive_path = &archives[0].path;
    let file = File::open(archive_path).unwrap();
    let dec = flate2::read::GzDecoder::new(file);
    let found_files = read_tar_entries(tar::Archive::new(dec));

    assert!(
        found_files.keys().any(|n| n.contains("app-a")),
        "should contain app-a: {:?}",
        found_files.keys().collect::<Vec<_>>()
    );
    assert!(
        !found_files.keys().any(|n| n.contains("app-b")),
        "should NOT contain app-b: {:?}",
        found_files.keys().collect::<Vec<_>>()
    );
}

#[test]
fn test_default_name_template_includes_amd64_suffix() {
    let tmpl = default_name_template();
    assert!(
        tmpl.contains("Amd64"),
        "default name template should contain Amd64 conditional: {tmpl}"
    );
    let bin_tmpl = default_binary_name_template();
    assert!(
        bin_tmpl.contains("Amd64"),
        "default binary name template should contain Amd64 conditional: {bin_tmpl}"
    );
}

#[test]
fn test_default_template_renders_amd64_v2_suffix() {
    use anodizer_core::config::Config;
    use anodizer_core::context::{Context, ContextOptions};

    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("ProjectName", "myapp");
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("Os", "linux");
    ctx.template_vars_mut().set("Arch", "amd64");
    ctx.template_vars_mut().set("Amd64", "v2");

    let result = ctx.render_template(default_name_template()).unwrap();
    assert_eq!(result, "myapp_1.0.0_linux_amd64v2");
}

#[test]
fn test_default_template_omits_amd64_v1_suffix() {
    use anodizer_core::config::Config;
    use anodizer_core::context::{Context, ContextOptions};

    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("ProjectName", "myapp");
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("Os", "linux");
    ctx.template_vars_mut().set("Arch", "amd64");
    ctx.template_vars_mut().set("Amd64", "v1");

    let result = ctx.render_template(default_name_template()).unwrap();
    assert_eq!(result, "myapp_1.0.0_linux_amd64");
}

// Windows binary-format archives get .exe suffix

#[test]
fn test_archive_binary_format_windows_appends_exe() {
    // Windows binaries keep their
    // executable suffix even when packaged as `format: binary`.
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    let bin_path = tmp.path().join("myapp.exe");
    fs::write(&bin_path, b"raw windows binary").unwrap();

    let crate_cfg = CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        archives: ArchivesConfig::Configs(vec![ArchiveConfig {
            name_template: Some(
                "{{ .ProjectName }}-{{ .Version }}-{{ .Os }}-{{ .Arch }}".to_string(),
            ),
            formats: Some(vec!["binary".to_string()]),
            ..Default::default()
        }]),
        ..Default::default()
    };

    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = dist.clone();
    config.crates = vec![crate_cfg];

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("Tag", "v1.0.0");

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin_path.clone(),
        target: Some("x86_64-pc-windows-msvc".to_string()),
        crate_name: "myapp".to_string(),
        metadata: {
            let mut m = HashMap::new();
            m.insert("binary".to_string(), "myapp".to_string());
            m
        },
        size: None,
    });

    ArchiveStage.run(&mut ctx).unwrap();

    let bins = ctx.artifacts.by_kind(ArtifactKind::UploadableBinary);
    assert_eq!(bins.len(), 1);
    let name = bins[0].path.file_name().unwrap().to_string_lossy();
    assert!(
        name.ends_with(".exe"),
        "Windows binary-format upload must end with .exe, got: {name}"
    );
    assert!(bins[0].path.exists());
}

#[test]
fn test_archive_meta_empty_files_hard_errors() {
    // meta archive with zero files must
    // hard-error rather than silently emit an empty archive. Previously was
    // a silent failure mode that masked a real config bug.
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let crate_cfg = CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        archives: ArchivesConfig::Configs(vec![ArchiveConfig {
            name_template: Some("{{ .ProjectName }}-meta".to_string()),
            formats: Some(vec!["tar.gz".to_string()]),
            meta: Some(true),
            // No files configured — auto-include is also disabled for meta.
            files: Some(vec![]),
            ..Default::default()
        }]),
        ..Default::default()
    };
    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = tmp.path().join("dist");
    config.crates = vec![crate_cfg];
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("Tag", "v1.0.0");

    let err = ArchiveStage
        .run(&mut ctx)
        .expect_err("meta archive with zero files must bail");
    let msg = format!("{:#}", err);
    assert!(
        msg.contains("meta archive") && msg.contains("zero files"),
        "error should name the meta/zero-files condition, got: {msg}"
    );
}

#[test]
fn test_archive_binary_format_linux_keeps_no_extension() {
    // Regression guard: Linux/macOS binary-format archives should NOT get .exe.
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    let bin_path = tmp.path().join("myapp");
    fs::write(&bin_path, b"raw linux binary").unwrap();

    let crate_cfg = CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        archives: ArchivesConfig::Configs(vec![ArchiveConfig {
            name_template: Some(
                "{{ .ProjectName }}-{{ .Version }}-{{ .Os }}-{{ .Arch }}".to_string(),
            ),
            formats: Some(vec!["binary".to_string()]),
            ..Default::default()
        }]),
        ..Default::default()
    };
    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = dist.clone();
    config.crates = vec![crate_cfg];
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("Tag", "v1.0.0");
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin_path.clone(),
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: {
            let mut m = HashMap::new();
            m.insert("binary".to_string(), "myapp".to_string());
            m
        },
        size: None,
    });
    ArchiveStage.run(&mut ctx).unwrap();
    let bins = ctx.artifacts.by_kind(ArtifactKind::UploadableBinary);
    assert_eq!(bins.len(), 1);
    let name = bins[0].path.file_name().unwrap().to_string_lossy();
    assert!(
        !name.ends_with(".exe"),
        "Linux binary-format upload should not get .exe, got: {name}"
    );
}

/// regression: in a multi-crate config with no explicit
/// `archive.name_template:`, every crate's archive must resolve to a
/// distinct filename. Pre-fix the canonical default
/// `{{ .ProjectName }}_{{ .Version }}_{{ .Os }}_{{ .Arch }}` produced
/// the same stem for every crate and caused the dry-run to emit
/// `Warning: artifact '<name>' already registered` once per crate.
#[test]
fn test_archive_multi_crate_default_template_uses_crate_name() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let bin_a = tmp.path().join("crate-a");
    fs::write(&bin_a, b"binary-a").unwrap();
    let bin_b = tmp.path().join("crate-b");
    fs::write(&bin_b, b"binary-b").unwrap();

    let mk_crate = |name: &str| CrateConfig {
        name: name.to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        archives: ArchivesConfig::Configs(vec![ArchiveConfig {
            formats: Some(vec!["tar.gz".to_string()]),
            ..Default::default()
        }]),
        ..Default::default()
    };

    let mut config = Config::default();
    config.project_name = "anodizer".to_string();
    config.dist = dist;
    config.crates = vec![mk_crate("crate-a"), mk_crate("crate-b")];

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("Tag", "v1.0.0");

    let mk_artifact = |bin: PathBuf, crate_name: &str, bin_name: &str| Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: crate_name.to_string(),
        metadata: {
            let mut m = HashMap::new();
            m.insert("binary".to_string(), bin_name.to_string());
            m
        },
        size: None,
    };
    ctx.artifacts.add(mk_artifact(bin_a, "crate-a", "crate-a"));
    ctx.artifacts.add(mk_artifact(bin_b, "crate-b", "crate-b"));

    ArchiveStage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 2, "two crates → two archives");
    let names: Vec<String> = archives
        .iter()
        .map(|a| a.metadata.get("name").cloned().unwrap_or_default())
        .collect();
    assert!(
        names.iter().any(|n| n.starts_with("crate-a_")),
        "crate-a archive must use CrateName: {names:?}"
    );
    assert!(
        names.iter().any(|n| n.starts_with("crate-b_")),
        "crate-b archive must use CrateName: {names:?}"
    );
    assert_ne!(
        names[0], names[1],
        "multi-crate archives must have distinct stems: {names:?}"
    );
}

/// a single-crate config keeps the canonical
/// `{{ .ProjectName }}_..` default — the multi-crate template change
/// is opt-in via crate count, not unconditional.
#[test]
fn test_archive_single_crate_keeps_project_name_default() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let bin = tmp.path().join("myapp");
    fs::write(&bin, b"binary").unwrap();

    let crate_cfg = CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        archives: ArchivesConfig::Configs(vec![ArchiveConfig {
            formats: Some(vec!["tar.gz".to_string()]),
            ..Default::default()
        }]),
        ..Default::default()
    };

    let mut config = Config::default();
    config.project_name = "myapp-project".to_string();
    config.dist = dist;
    config.crates = vec![crate_cfg];

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("Tag", "v1.0.0");

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: {
            let mut m = HashMap::new();
            m.insert("binary".to_string(), "myapp".to_string());
            m
        },
        size: None,
    });

    ArchiveStage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 1);
    let name = archives[0]
        .metadata
        .get("name")
        .cloned()
        .unwrap_or_default();
    assert!(
        name.starts_with("myapp-project_"),
        "single-crate config must keep ProjectName-keyed default: {name}"
    );
}

// 2026-05-08 second-opinion parity audit regressions (C1, C2, Q-arch1)

/// Build stage writes the canonical `DynamicallyLinked` extra key
/// (mirrors `artifact.ExtranDynLink`). The archive stage previously read a
/// snake-case `dynamically_linked`, so the propagation never fired and the
/// resulting archive's `ndynlink` flag was always absent. Confirm the
/// camel-case key is honored end-to-end.
#[test]
fn test_archive_dynlink_propagation_uses_canonical_key() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, CrateConfig};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    let bin_path = tmp.path().join("myapp");
    fs::write(&bin_path, b"binary").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist)
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                formats: Some(vec!["tar.gz".to_string()]),
                ..Default::default()
            }]),
            ..Default::default()
        }])
        .build();

    let mut meta = HashMap::new();
    meta.insert("binary".to_string(), "myapp".to_string());
    // Canonical key — see the `DynamicallyLinked` extra.
    meta.insert("DynamicallyLinked".to_string(), "true".to_string());

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin_path,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: meta,
        size: None,
    });

    ArchiveStage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 1);
    assert_eq!(
        archives[0].metadata.get("ndynlink").map(String::as_str),
        Some("true"),
        "archive must mark `ndynlink` when source binary carries the canonical \
         `DynamicallyLinked` GR extra"
    );
}

/// C2 — Archive metadata previously dropped `amd64_variant` so publishers
/// (winget/scoop/aur/krew) that filter on it would silently match v2/v3/v4
/// binaries as v1 (the first binary's amd64 variant wins).
#[test]
fn test_archive_amd64_variant_propagated_from_first_binary() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, CrateConfig};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    let bin_path = tmp.path().join("myapp");
    fs::write(&bin_path, b"binary").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist)
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                formats: Some(vec!["tar.gz".to_string()]),
                ..Default::default()
            }]),
            ..Default::default()
        }])
        .build();

    let mut meta = HashMap::new();
    meta.insert("binary".to_string(), "myapp".to_string());
    meta.insert("amd64_variant".to_string(), "v3".to_string());

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin_path,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: meta,
        size: None,
    });

    ArchiveStage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 1);
    assert_eq!(
        archives[0]
            .metadata
            .get("amd64_variant")
            .map(String::as_str),
        Some("v3"),
        "archive metadata must copy `amd64_variant` from the first source binary \
         so publisher filters resolve the correct microarch variant"
    );
}

/// The default name template's `Amd64 != "v1"` clause must see the GROUP's
/// real micro-arch level, not the bare target-derived baseline: a v3-tuned
/// group names its archive `…_amd64v3.tar.gz` (the suffix its binaries were
/// built with), while an untagged group keeps the historical suffix-free
/// `…_amd64.tar.gz`.
#[test]
fn test_archive_default_name_renders_group_amd64_variant_suffix() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, CrateConfig};
    use anodizer_core::test_helpers::TestContextBuilder;

    for (variant, expected) in [
        (Some("v3"), "myapp_1.0.0_linux_amd64v3.tar.gz"),
        (None, "myapp_1.0.0_linux_amd64.tar.gz"),
    ] {
        let tmp = TempDir::new().unwrap();
        let dist = tmp.path().join("dist");
        let bin_path = tmp.path().join("myapp");
        fs::write(&bin_path, b"binary").unwrap();

        let mut ctx = TestContextBuilder::new()
            .project_name("myapp")
            .tag("v1.0.0")
            .dist(dist)
            .crates(vec![CrateConfig {
                name: "myapp".to_string(),
                path: ".".to_string(),
                tag_template: Some("v{{ .Version }}".to_string()),
                archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                    formats: Some(vec!["tar.gz".to_string()]),
                    ..Default::default()
                }]),
                ..Default::default()
            }])
            .build();

        let mut meta = HashMap::new();
        meta.insert("binary".to_string(), "myapp".to_string());
        if let Some(v) = variant {
            meta.insert("amd64_variant".to_string(), v.to_string());
        }

        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Binary,
            name: String::new(),
            path: bin_path,
            target: Some("x86_64-unknown-linux-gnu".to_string()),
            crate_name: "myapp".to_string(),
            metadata: meta,
            size: None,
        });

        ArchiveStage.run(&mut ctx).unwrap();

        let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
        assert_eq!(archives.len(), 1);
        assert_eq!(
            archives[0].name, expected,
            "default archive name for amd64_variant={variant:?}"
        );
    }
}

/// A user `name_template` referencing `{{ Amd64 }}` on a v3-tuned group must
/// render the group's real level (v3) instead of the target-derived "v1" baseline.
#[test]
fn test_archive_user_template_amd64_var_renders_group_variant() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, CrateConfig};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    let bin_path = tmp.path().join("myapp");
    fs::write(&bin_path, b"binary").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist)
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                formats: Some(vec!["tar.gz".to_string()]),
                name_template: Some("{{ .ProjectName }}_{{ Amd64 }}".to_string()),
                ..Default::default()
            }]),
            ..Default::default()
        }])
        .build();

    let mut meta = HashMap::new();
    meta.insert("binary".to_string(), "myapp".to_string());
    meta.insert("amd64_variant".to_string(), "v3".to_string());

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin_path,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: meta,
        size: None,
    });

    ArchiveStage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 1);
    assert_eq!(
        archives[0].name, "myapp_v3.tar.gz",
        "user template `{{{{ Amd64 }}}}` must render the group's variant, not the v1 baseline"
    );
}

/// Q-arch1 — Multi-crate archives must render `{{ .ProjectName }}` to the
/// per-crate name (with `{{ .CrateName }}` still available separately) so
/// configs whose name templates reference `ProjectName`
/// see equivalent filenames. The `default_name_template_multi_crate()`
/// also resolves to the canonical shape after the iteration override.
#[test]
fn test_multi_crate_archive_projectname_resolves_to_crate() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, CrateConfig};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    let bin_a = tmp.path().join("crate-a");
    let bin_b = tmp.path().join("crate-b");
    fs::write(&bin_a, b"a").unwrap();
    fs::write(&bin_b, b"b").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("workspace")
        .tag("v1.0.0")
        .dist(dist)
        .crates(vec![
            CrateConfig {
                name: "crate-a".to_string(),
                path: "crate-a".to_string(),
                tag_template: Some("v{{ .Version }}".to_string()),
                archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                    name_template: Some(
                        "{{ .ProjectName }}-{{ .Version }}-{{ .Os }}-{{ .Arch }}".to_string(),
                    ),
                    formats: Some(vec!["tar.gz".to_string()]),
                    ..Default::default()
                }]),
                ..Default::default()
            },
            CrateConfig {
                name: "crate-b".to_string(),
                path: "crate-b".to_string(),
                tag_template: Some("v{{ .Version }}".to_string()),
                archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                    name_template: Some(
                        "{{ .ProjectName }}-{{ .Version }}-{{ .Os }}-{{ .Arch }}".to_string(),
                    ),
                    formats: Some(vec!["tar.gz".to_string()]),
                    ..Default::default()
                }]),
                ..Default::default()
            },
        ])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin_a,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "crate-a".to_string(),
        metadata: HashMap::from([("binary".to_string(), "crate-a".to_string())]),
        size: None,
    });
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin_b,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "crate-b".to_string(),
        metadata: HashMap::from([("binary".to_string(), "crate-b".to_string())]),
        size: None,
    });

    ArchiveStage.run(&mut ctx).unwrap();

    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 2);
    let names: Vec<String> = archives
        .iter()
        .filter_map(|a| a.metadata.get("name").cloned())
        .collect();
    assert!(
        names.iter().any(|n| n == "crate-a-1.0.0-linux-amd64"),
        "expected crate-a archive stem in {names:?}"
    );
    assert!(
        names.iter().any(|n| n == "crate-b-1.0.0-linux-amd64"),
        "expected crate-b archive stem in {names:?}"
    );
    // Global ProjectName template var must be restored after the multi-crate
    // iteration so downstream stages still see the workspace project name.
    assert_eq!(
        ctx.template_vars().get("ProjectName").map(String::as_str),
        Some("workspace"),
    );
}

// SOURCE_DATE_EPOCH byte-stability regression
//
// stage-archive's tar writer reads `mtime` from the SDE-derived value
// resolved in `run.rs` (CommitTimestamp template var or SOURCE_DATE_EPOCH
// env override). stage-archive has no `Utc::now()` / `SystemTime::now()`
// callsites, so this test only checks the contract that
// `create_tar` with the same `mtime` produces byte-identical output
// across calls. A future refactor that introduces a clock read inside
// `write_tar_entries` (e.g. defaulting an mtime when None) regresses
// this test.

#[test]
fn archive_byte_stable_for_same_sde() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("hello.txt");
    fs::write(&src, b"hello world").unwrap();

    let out_a = tmp.path().join("a.tar");
    let out_b = tmp.path().join("b.tar");

    // Same SDE-derived mtime for both runs. Pinned value: SDE 1_715_000_000.
    let mtime = Some(1_715_000_000u64);

    formats::create_tar(
        &[src.as_path()],
        &out_a,
        Some(tmp.path()),
        None,
        mtime,
        None,
    )
    .expect("create_tar a");
    formats::create_tar(
        &[src.as_path()],
        &out_b,
        Some(tmp.path()),
        None,
        mtime,
        None,
    )
    .expect("create_tar b");

    let bytes_a = fs::read(&out_a).unwrap();
    let bytes_b = fs::read(&out_b).unwrap();
    assert_eq!(
        bytes_a, bytes_b,
        "tar archives built with the same SDE-derived mtime must be byte-identical"
    );
}

#[test]
fn archive_byte_differs_for_different_sde() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("hello.txt");
    fs::write(&src, b"hello world").unwrap();

    let out_a = tmp.path().join("a.tar");
    let out_b = tmp.path().join("b.tar");

    formats::create_tar(
        &[src.as_path()],
        &out_a,
        Some(tmp.path()),
        None,
        Some(1_715_000_000u64),
        None,
    )
    .expect("create_tar a");
    formats::create_tar(
        &[src.as_path()],
        &out_b,
        Some(tmp.path()),
        None,
        Some(1_716_000_000u64),
        None,
    )
    .expect("create_tar b");

    let bytes_a = fs::read(&out_a).unwrap();
    let bytes_b = fs::read(&out_b).unwrap();
    assert_ne!(
        bytes_a, bytes_b,
        "different mtimes must produce different tar bytes (sanity check on SDE wiring)"
    );
}

// archive before/after hooks

/// Drive ArchiveStage with a configured `hooks.before` + `hooks.after`
/// pair that touches sentinel files, then return the sentinel paths so
/// the test can assert which hooks fired.
fn run_with_hook_sentinels(
    crate_dir: &Path,
    dist: PathBuf,
    formats: Vec<String>,
    before_sentinel: &Path,
    after_sentinel: &Path,
) -> anyhow::Result<()> {
    use anodizer_core::config::{
        ArchiveConfig, ArchiveHooksConfig, ArchivesConfig, CrateConfig, HookEntry,
    };
    use anodizer_core::test_helpers::TestContextBuilder;

    let bin_path = crate_dir.join("myapp");
    fs::write(&bin_path, b"fake binary").unwrap();

    // Templated paths so {{ Format }} ends up in the touch target — that is how
    // per-format firing is verified.
    let shell = anodizer_core::test_helpers::shell_script::HookShell::on_this_host();
    let with_format =
        |p: &Path| std::path::PathBuf::from(format!("{}.{{{{ Format }}}}", p.display()));
    let before_cmd = shell.write_literal("fired", &with_format(before_sentinel));
    let after_cmd = shell.write_literal("fired", &with_format(after_sentinel));

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist)
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ Version }}".to_string()),
            archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                id: Some("default".to_string()),
                name_template: Some("{{ ProjectName }}-{{ Version }}".to_string()),
                formats: Some(formats),
                hooks: Some(ArchiveHooksConfig {
                    before: Some(vec![HookEntry::Simple(before_cmd)]),
                    after: Some(vec![HookEntry::Simple(after_cmd)]),
                }),
                ..Default::default()
            }]),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin_path,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: {
            let mut m = HashMap::new();
            m.insert("binary".to_string(), "myapp".to_string());
            m
        },
        size: None,
    });

    let stage = ArchiveStage;
    stage.run(&mut ctx)
}

#[test]
fn archive_hooks_skipped_for_binary_format() {
    let tmp = TempDir::new().unwrap();
    let before = tmp.path().join("BEFORE");
    let after = tmp.path().join("AFTER");

    run_with_hook_sentinels(
        tmp.path(),
        tmp.path().join("dist"),
        vec!["binary".to_string()],
        &before,
        &after,
    )
    .expect("archive stage runs for binary format");

    // Contract: hooks skipped when format is `binary`. The sentinels
    // would be `BEFORE.binary` / `AFTER.binary` if the hooks had fired.
    let before_marker = tmp.path().join("BEFORE.binary");
    let after_marker = tmp.path().join("AFTER.binary");
    assert!(
        !before_marker.exists(),
        "before hook MUST NOT fire for format: binary"
    );
    assert!(
        !after_marker.exists(),
        "after hook MUST NOT fire for format: binary"
    );
}

#[test]
fn archive_hooks_run_per_format() {
    let tmp = TempDir::new().unwrap();
    let before = tmp.path().join("BEFORE");
    let after = tmp.path().join("AFTER");

    run_with_hook_sentinels(
        tmp.path(),
        tmp.path().join("dist"),
        vec!["tar.gz".to_string(), "zip".to_string()],
        &before,
        &after,
    )
    .expect("archive stage runs for multi-format");

    // Contract: "If multiple formats are set, hooks will be executed
    // for each format". Each format must observe
    // its own `.Format` value so the per-format `touch X.{{ Format }}`
    // creates one sentinel per format.
    let before_tar = tmp.path().join("BEFORE.tar.gz");
    let before_zip = tmp.path().join("BEFORE.zip");
    let after_tar = tmp.path().join("AFTER.tar.gz");
    let after_zip = tmp.path().join("AFTER.zip");
    assert!(
        before_tar.exists(),
        "before hook must fire for tar.gz format"
    );
    assert!(before_zip.exists(), "before hook must fire for zip format");
    assert!(after_tar.exists(), "after hook must fire for tar.gz format");
    assert!(after_zip.exists(), "after hook must fire for zip format");
}

#[test]
fn archive_after_hook_sees_artifact_path() {
    use anodizer_core::config::{
        ArchiveConfig, ArchiveHooksConfig, ArchivesConfig, CrateConfig, HookEntry,
    };
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    let bin_path = tmp.path().join("myapp");
    fs::write(&bin_path, b"fake binary").unwrap();

    let sentinel = tmp.path().join("SAW_ARTIFACT");
    // `.ArtifactPath` must be resolved to a non-empty value for the
    // after-hook so users can post-process the just-written archive.
    let after_cmd = anodizer_core::test_helpers::shell_script::HookShell::on_this_host()
        .write_literal("{{ ArtifactPath }}", &sentinel);

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist)
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ Version }}".to_string()),
            archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                id: Some("default".to_string()),
                name_template: Some("{{ ProjectName }}-{{ Version }}".to_string()),
                formats: Some(vec!["tar.gz".to_string()]),
                hooks: Some(ArchiveHooksConfig {
                    before: None,
                    after: Some(vec![HookEntry::Simple(after_cmd)]),
                }),
                ..Default::default()
            }]),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin_path,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: {
            let mut m = HashMap::new();
            m.insert("binary".to_string(), "myapp".to_string());
            m
        },
        size: None,
    });

    let stage = ArchiveStage;
    stage.run(&mut ctx).expect("archive stage runs");

    let seen = fs::read_to_string(&sentinel).expect("the after-hook ran");
    assert!(
        !seen.trim().is_empty(),
        "after-hook must see `.ArtifactPath` populated"
    );
}

/// The `before:` hook must observe THIS archive's `.ArtifactName` —
/// previously the Artifact* vars were seeded only after the write, so a
/// before-hook fired against a stale (or empty, on the first iteration)
/// value. The hook touches a file named with `{{ .ArtifactName }}`; that
/// file must equal the archive filename the stage actually produces.
#[test]
fn archive_before_hook_sees_artifact_name() {
    use anodizer_core::config::{
        ArchiveConfig, ArchiveHooksConfig, ArchivesConfig, CrateConfig, HookEntry,
    };
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    let bin_path = tmp.path().join("myapp");
    fs::write(&bin_path, b"fake binary").unwrap();

    let marker_dir = tmp.path().join("seen");
    fs::create_dir_all(&marker_dir).unwrap();
    // Touch `<marker_dir>/<ArtifactName>`: if the before-hook sees the
    // populated name the file is `myapp-1.0.0.tar.gz`; if it sees an empty
    // value the touch target collapses to the directory itself and no
    // archive-named file appears.
    let before_cmd = anodizer_core::test_helpers::shell_script::HookShell::on_this_host()
        .write_literal("fired", &marker_dir.join("{{ ArtifactName }}"));

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist)
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ Version }}".to_string()),
            archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                id: Some("default".to_string()),
                name_template: Some("{{ ProjectName }}-{{ Version }}".to_string()),
                formats: Some(vec!["tar.gz".to_string()]),
                hooks: Some(ArchiveHooksConfig {
                    before: Some(vec![HookEntry::Simple(before_cmd)]),
                    after: None,
                }),
                ..Default::default()
            }]),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin_path,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: {
            let mut m = HashMap::new();
            m.insert("binary".to_string(), "myapp".to_string());
            m
        },
        size: None,
    });

    let stage = ArchiveStage;
    stage.run(&mut ctx).expect("archive stage runs");

    assert!(
        marker_dir.join("myapp-1.0.0.tar.gz").exists(),
        "before-hook must see `.ArtifactName` set to this archive's filename \
         (marker dir contents: {:?})",
        fs::read_dir(&marker_dir)
            .map(|rd| rd
                .filter_map(|e| e.ok().map(|e| e.file_name()))
                .collect::<Vec<_>>())
            .unwrap_or_default()
    );
}

/// `archives[].templated_files` must render once per (target, format)
/// pair, with `.Format` resolving to the current archive's format string
/// in the rendered output path.
///
/// Setup: one crate with one binary, archives configured with
/// `formats: [tar.gz, zip]` and a single `templated_files` entry whose
/// `dst` embeds `{{ .Format }}`. After running the stage, two archives
/// are produced (one per format) and each must contain the templated
/// file rendered with its own `.Format` value.
#[test]
fn test_archive_templated_files_per_format() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, CrateConfig, TemplateFileConfig};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    let staging_root = dist.join(".archive-templated");

    // Stand up the source template file referenced by templated_files.src.
    // It renders to a body that embeds .Format so the assertion can cover
    // contents, not just the dst path.
    let tpl_path = tmp.path().join("formats.tpl");
    fs::write(&tpl_path, "format={{ .Format }}\n").unwrap();

    let bin_path = tmp.path().join("myapp");
    fs::write(&bin_path, b"fake binary").unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist)
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                name_template: Some(
                    "{{ .ProjectName }}-{{ .Version }}-{{ .Os }}-{{ .Arch }}".to_string(),
                ),
                formats: Some(vec!["tar.gz".to_string(), "zip".to_string()]),
                format_overrides: None,
                files: None,
                binaries: None,
                wrap_in_directory: None,
                templated_files: Some(vec![TemplateFileConfig {
                    id: Some("formats".to_string()),
                    src: tpl_path.to_string_lossy().to_string(),
                    // .Format embedded in dst — must resolve per archive.
                    dst: "{{ .Format }}/info.txt".to_string(),
                    mode: None,
                    skip: None,
                }]),
                ..Default::default()
            }]),
            ..Default::default()
        }])
        .build();

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin_path,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: {
            let mut m = HashMap::new();
            m.insert("binary".to_string(), "myapp".to_string());
            m
        },
        size: None,
    });

    let stage = ArchiveStage;
    stage.run(&mut ctx).expect("archive stage runs");

    // Two archives: one .tar.gz, one .zip.
    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 2, "expected one archive per format");

    let tar_archive = archives
        .iter()
        .find(|a| a.path.to_string_lossy().ends_with(".tar.gz"))
        .expect(".tar.gz archive must exist");
    let zip_archive = archives
        .iter()
        .find(|a| a.path.to_string_lossy().ends_with(".zip"))
        .expect(".zip archive must exist");

    // .tar.gz: read entries, look for `tar.gz/info.txt`.
    let file = File::open(&tar_archive.path).unwrap();
    let dec = flate2::read::GzDecoder::new(file);
    let tar_entries = read_tar_entries(tar::Archive::new(dec));
    let tar_dst = "tar.gz/info.txt";
    assert!(
        tar_entries.contains_key(tar_dst),
        ".tar.gz archive must contain `{tar_dst}`; got entries: {:?}",
        tar_entries.keys().collect::<Vec<_>>()
    );
    assert_eq!(
        tar_entries[tar_dst],
        b"format=tar.gz\n".to_vec(),
        ".Format must resolve to 'tar.gz' inside the rendered file body"
    );

    // .zip: enumerate entries, look for `zip/info.txt`.
    let file = File::open(&zip_archive.path).unwrap();
    let mut zip = zip::ZipArchive::new(file).unwrap();
    let zip_dst = "zip/info.txt";
    let mut zip_body = Vec::new();
    let mut found_zip = false;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).unwrap();
        if entry.name().unwrap() == zip_dst {
            std::io::Read::read_to_end(&mut entry, &mut zip_body).unwrap();
            found_zip = true;
            break;
        }
    }
    assert!(
        found_zip,
        ".zip archive must contain `{zip_dst}` — .Format must resolve to 'zip'"
    );
    assert_eq!(
        zip_body,
        b"format=zip\n".to_vec(),
        ".Format must resolve to 'zip' inside the rendered file body"
    );

    // The templated_files staging tree must not persist in dist/ after the
    // stage completes — its contents are already packed into the archives.
    assert!(
        !staging_root.exists(),
        "templated_files staging dir must be removed after archiving, found {}",
        staging_root.display()
    );
}

// completions / manpages generation (mode A run-binary, B harvest, C copy)

use anodizer_core::config::CompletionsConfig;
// Manpage generation is exercised only on unix (the manpage fixtures and
// their assertions are unix-gated), so this config type is in scope there.
#[cfg(unix)]
use anodizer_core::config::ManpagesConfig;
use anodizer_core::context::{Context, ContextOptions};

/// Build a minimal single-crate Context with one binary registered for the
/// host-native target, so mode-A generation (which runs the host binary) is
/// exercisable. `archives` holds the (single) archive config under test.
fn host_completion_ctx(
    tmp: &TempDir,
    dist: &std::path::Path,
    archive: anodizer_core::config::ArchiveConfig,
    binary_path: &std::path::Path,
) -> Context {
    use anodizer_core::config::{ArchivesConfig, Config, CrateConfig};
    let host = anodizer_core::partial::detect_host_target()
        .expect("host target detection must succeed in test env");

    let crate_cfg = CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        archives: ArchivesConfig::Configs(vec![archive]),
        ..Default::default()
    };
    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = dist.to_path_buf();
    config.crates = vec![crate_cfg];

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("Tag", "v1.0.0");
    ctx.options.project_root = Some(tmp.path().to_path_buf());

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: binary_path.to_path_buf(),
        target: Some(host),
        crate_name: "myapp".to_string(),
        metadata: {
            let mut m = HashMap::new();
            m.insert("binary".to_string(), "myapp".to_string());
            m
        },
        size: None,
    });
    ctx
}

/// Read the single produced archive's entries.
fn read_only_archive(ctx: &Context) -> HashMap<String, Vec<u8>> {
    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 1, "expected exactly one archive");
    let file = File::open(&archives[0].path).unwrap();
    let dec = flate2::read::GzDecoder::new(file);
    read_tar_entries(tar::Archive::new(dec))
}

// unix-only: writes + executes a `#!/bin/sh` fake binary (shebang + exec bit are no-ops on Windows).
#[cfg(unix)]
#[test]
fn mode_a_generates_one_file_per_shell_and_bundles() {
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    // Fake "binary": a shell script that emits per-shell completion text.
    // mode-A renders `{{ .ArtifactPath }} completions {{ .Shell }}`.
    let bin = tmp.path().join("myapp");
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &bin,
        "#!/bin/sh\necho \"completion-for-$2\"\n",
    );

    let archive = anodizer_core::config::ArchiveConfig {
        name_template: Some("{{ .ProjectName }}-{{ .Os }}-{{ .Arch }}".to_string()),
        formats: Some(vec!["tar.gz".to_string()]),
        completions: Some(CompletionsConfig {
            generate: Some("{{ .ArtifactPath }} completions {{ .Shell }}".to_string()),
            // Arbitrary shells incl. nushell + elvish (NOT just the 4 common).
            shells: Some(vec![
                "bash".to_string(),
                "zsh".to_string(),
                "fish".to_string(),
                "nushell".to_string(),
                "elvish".to_string(),
            ]),
            dst: Some("completions/".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };

    let mut ctx = host_completion_ctx(&tmp, &dist, archive, &bin);
    ArchiveStage.run(&mut ctx).unwrap();

    let entries = read_only_archive(&ctx);
    // clap_complete filename convention per shell:
    let want = [
        ("completions/myapp", "completion-for-bash\n"),
        ("completions/_myapp", "completion-for-zsh\n"),
        ("completions/myapp.fish", "completion-for-fish\n"),
        ("completions/myapp.nu", "completion-for-nushell\n"),
        ("completions/myapp.elv", "completion-for-elvish\n"),
    ];
    for (name, body) in want {
        let got = entries.get(name).unwrap_or_else(|| {
            panic!(
                "archive missing {name}; have {:?}",
                entries.keys().collect::<Vec<_>>()
            )
        });
        assert_eq!(String::from_utf8_lossy(got), body, "wrong body for {name}");
    }

    // Shared dist staging location for nfpm single-source-of-truth.
    let staged = dist.join(".completions").join("myapp").join("myapp.fish");
    assert!(
        staged.exists(),
        "generated file must persist in dist staging for nfpm reuse"
    );
}

// unix-only: writes + executes a `#!/bin/sh` fake binary (shebang + exec bit are no-ops on Windows).
#[cfg(unix)]
#[test]
fn mode_a_manpage_generates_and_bundles() {
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    let bin = tmp.path().join("myapp");
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &bin,
        "#!/bin/sh\necho '.TH MYAPP 1'\n",
    );

    let archive = anodizer_core::config::ArchiveConfig {
        name_template: Some("{{ .ProjectName }}-{{ .Os }}-{{ .Arch }}".to_string()),
        formats: Some(vec!["tar.gz".to_string()]),
        manpages: Some(ManpagesConfig {
            generate: Some("{{ .ArtifactPath }} --man".to_string()),
            dst: Some("man/man1/".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut ctx = host_completion_ctx(&tmp, &dist, archive, &bin);
    ArchiveStage.run(&mut ctx).unwrap();

    let entries = read_only_archive(&ctx);
    let man = entries.get("man/man1/myapp.1").unwrap_or_else(|| {
        panic!(
            "missing man page; have {:?}",
            entries.keys().collect::<Vec<_>>()
        )
    });
    assert_eq!(String::from_utf8_lossy(man), ".TH MYAPP 1\n");
}

#[test]
fn mode_b_harvests_build_out_glob() {
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    let bin = tmp.path().join("myapp");
    fs::write(&bin, b"binary").unwrap();

    // Simulate a build.rs OUT_DIR with completion files already written.
    let out_dir = tmp.path().join("target/x/release/build/myapp-abc/out");
    fs::create_dir_all(&out_dir).unwrap();
    fs::write(out_dir.join("myapp.bash"), b"bash-comp").unwrap();
    fs::write(out_dir.join("myapp.fish"), b"fish-comp").unwrap();

    let glob = format!(
        "{}/**/out/{{{{ .Binary }}}}.{{bash,fish}}",
        tmp.path().display()
    );
    let archive = anodizer_core::config::ArchiveConfig {
        name_template: Some("{{ .ProjectName }}-{{ .Os }}-{{ .Arch }}".to_string()),
        formats: Some(vec!["tar.gz".to_string()]),
        completions: Some(CompletionsConfig {
            from_build_out: Some(glob),
            dst: Some("completions/".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut ctx = host_completion_ctx(&tmp, &dist, archive, &bin);
    ArchiveStage.run(&mut ctx).unwrap();

    let entries = read_only_archive(&ctx);
    assert_eq!(
        String::from_utf8_lossy(
            entries
                .get("completions/myapp.bash")
                .expect("bash harvested")
        ),
        "bash-comp"
    );
    assert_eq!(
        String::from_utf8_lossy(
            entries
                .get("completions/myapp.fish")
                .expect("fish harvested")
        ),
        "fish-comp"
    );
}

#[test]
fn mode_c_copies_committed_files() {
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    let bin = tmp.path().join("myapp");
    fs::write(&bin, b"binary").unwrap();

    // Committed completion files under the crate dir (project_root = tmp).
    let contrib = tmp.path().join("contrib/completion");
    fs::create_dir_all(&contrib).unwrap();
    fs::write(contrib.join("myapp.bash"), b"committed-bash").unwrap();

    let archive = anodizer_core::config::ArchiveConfig {
        name_template: Some("{{ .ProjectName }}-{{ .Os }}-{{ .Arch }}".to_string()),
        formats: Some(vec!["tar.gz".to_string()]),
        completions: Some(CompletionsConfig {
            copy: Some("contrib/completion/*".to_string()),
            dst: Some("completions/".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut ctx = host_completion_ctx(&tmp, &dist, archive, &bin);
    ArchiveStage.run(&mut ctx).unwrap();

    let entries = read_only_archive(&ctx);
    assert_eq!(
        String::from_utf8_lossy(entries.get("completions/myapp.bash").expect("copied")),
        "committed-bash"
    );
}

#[test]
fn mode_a_no_host_native_artifact_errors() {
    use anodizer_core::config::{ArchivesConfig, Config, CrateConfig};
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    let bin = tmp.path().join("myapp");
    fs::write(&bin, b"binary").unwrap();

    let archive = anodizer_core::config::ArchiveConfig {
        formats: Some(vec!["tar.gz".to_string()]),
        completions: Some(CompletionsConfig {
            generate: Some("{{ .ArtifactPath }} completions {{ .Shell }}".to_string()),
            shells: Some(vec!["bash".to_string()]),
            ..Default::default()
        }),
        ..Default::default()
    };
    let crate_cfg = CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        archives: ArchivesConfig::Configs(vec![archive]),
        ..Default::default()
    };
    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = dist.clone();
    config.crates = vec![crate_cfg];
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.options.project_root = Some(tmp.path().to_path_buf());

    // Register the binary for a deliberately NON-host target (pure cross).
    let cross = "aarch64-unknown-linux-musl";
    let host = anodizer_core::partial::detect_host_target().unwrap();
    let cross = if cross == host {
        "x86_64-pc-windows-gnu"
    } else {
        cross
    };
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin.clone(),
        target: Some(cross.to_string()),
        crate_name: "myapp".to_string(),
        metadata: {
            let mut m = HashMap::new();
            m.insert("binary".to_string(), "myapp".to_string());
            m
        },
        size: None,
    });

    let err = ArchiveStage.run(&mut ctx).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("host-native binary") && msg.contains("from_build_out"),
        "expected clear mode-A host-missing error, got: {msg}"
    );
}

// unix-only: writes + executes a `#!/bin/sh` fake binary (shebang + exec bit are no-ops on Windows).
#[cfg(unix)]
#[test]
fn workspace_per_crate_completions_resolve_per_crate() {
    use anodizer_core::config::{ArchivesConfig, Config, CrateConfig};
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    let host = anodizer_core::partial::detect_host_target().unwrap();

    let make_bin = |name: &str| {
        let p = tmp.path().join(name);
        anodizer_core::test_helpers::fake_tool::write_executable_script(
            &p,
            &format!("#!/bin/sh\necho \"{name}-$2\"\n"),
        );
        p
    };
    let bin_a = make_bin("aaa");
    let bin_b = make_bin("bbb");

    let mk_crate = |name: &str| CrateConfig {
        name: name.to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        archives: ArchivesConfig::Configs(vec![anodizer_core::config::ArchiveConfig {
            name_template: Some("{{ .CrateName }}-{{ .Os }}-{{ .Arch }}".to_string()),
            formats: Some(vec!["tar.gz".to_string()]),
            completions: Some(CompletionsConfig {
                generate: Some("{{ .ArtifactPath }} completions {{ .Shell }}".to_string()),
                shells: Some(vec!["fish".to_string()]),
                dst: Some("completions/".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }]),
        ..Default::default()
    };

    let mut config = Config::default();
    config.project_name = "ws".to_string();
    config.dist = dist.clone();
    config.crates = vec![mk_crate("aaa"), mk_crate("bbb")];

    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.options.project_root = Some(tmp.path().to_path_buf());

    for (cname, bpath, binname) in [("aaa", &bin_a, "aaa"), ("bbb", &bin_b, "bbb")] {
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Binary,
            name: String::new(),
            path: bpath.clone(),
            target: Some(host.clone()),
            crate_name: cname.to_string(),
            metadata: {
                let mut m = HashMap::new();
                m.insert("binary".to_string(), binname.to_string());
                m
            },
            size: None,
        });
    }

    ArchiveStage.run(&mut ctx).unwrap();

    // Each crate's archive must carry ITS binary's completion output.
    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 2);
    for ar in archives {
        let file = File::open(&ar.path).unwrap();
        let dec = flate2::read::GzDecoder::new(file);
        let entries = read_tar_entries(tar::Archive::new(dec));
        let body = entries
            .get(&format!("completions/{}.fish", ar.crate_name))
            .unwrap_or_else(|| panic!("crate {} missing its completion file", ar.crate_name));
        assert_eq!(
            String::from_utf8_lossy(body),
            format!("{}-fish\n", ar.crate_name),
            "per-crate completion resolution: {} must run its own binary",
            ar.crate_name
        );
    }
}

// unix-only: writes + executes a `#!/bin/sh` fake binary (shebang + exec bit are no-ops on Windows).
#[cfg(unix)]
#[test]
fn mode_a_shell_var_does_not_leak_into_manpage_or_archive_name() {
    // After mode-A completion generation binds `{{ .Shell }}` per shell, the
    // var MUST be cleared so it does not bleed into the man-page `generate:`
    // command (shell=None) or subsequent archive-name rendering. Regression
    // for the per-crate-scoped clear that ran too late.
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    let bin = tmp.path().join("myapp");
    // Completions echo their shell; the man "command" echoes whatever Shell
    // resolves to at man-gen time — proving the leak (or its absence).
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &bin,
        "#!/bin/sh\nif [ \"$1\" = completions ]; then echo \"comp-$2\"; else echo \"shell=[$SHELL_PROBE]\"; fi\n",
    );

    let archive = anodizer_core::config::ArchiveConfig {
        // Archive name embeds {{ .Shell }} too: after a mode-A run it must
        // render empty, so the stem is "myapp--linux-amd64" (no shell).
        name_template: Some("{{ .ProjectName }}-{{ .Shell }}-{{ .Os }}-{{ .Arch }}".to_string()),
        formats: Some(vec!["tar.gz".to_string()]),
        completions: Some(CompletionsConfig {
            generate: Some("{{ .ArtifactPath }} completions {{ .Shell }}".to_string()),
            shells: Some(vec!["bash".to_string(), "zsh".to_string()]),
            dst: Some("completions/".to_string()),
            ..Default::default()
        }),
        manpages: Some(ManpagesConfig {
            // SHELL_PROBE is set from {{ .Shell }} — a stale binding would make
            // the man body read `shell=[zsh]` (the last completion shell).
            generate: Some("SHELL_PROBE='{{ .Shell }}' {{ .ArtifactPath }} --man".to_string()),
            dst: Some("man/man1/".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };

    let mut ctx = host_completion_ctx(&tmp, &dist, archive, &bin);
    ArchiveStage.run(&mut ctx).unwrap();

    let entries = read_only_archive(&ctx);

    // 1. Man page must see an EMPTY Shell (cleared after completion gen).
    let man = entries.get("man/man1/myapp.1").unwrap_or_else(|| {
        panic!(
            "missing man page; have {:?}",
            entries.keys().collect::<Vec<_>>()
        )
    });
    assert_eq!(
        String::from_utf8_lossy(man),
        "shell=[]\n",
        "Shell leaked into man-page generation (should be empty, got stale completion shell)"
    );

    // 2. Archive name must render {{ .Shell }} as empty, not "zsh".
    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 1);
    let stem = archives[0]
        .path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .to_string();
    // The name_template ends in `{{ .Os }}-{{ .Arch }}`, which the archive
    // stage renders via `map_target(host_target)`. Derive the same tokens here
    // so the expectation is correct on any host (linux-amd64, darwin-arm64, …);
    // a hardcoded `linux-amd64` would false-fail on macOS/Windows runners. With
    // `{{ .Shell }}` cleared, the template yields the double-dash `myapp--`.
    let (os, arch) =
        anodizer_core::target::map_target(&anodizer_core::partial::detect_host_target().unwrap());
    assert_eq!(
        stem,
        format!("myapp--{os}-{arch}.tar.gz"),
        "Shell leaked into archive name template (should be empty)"
    );
}

// unix-only: writes + executes a `#!/bin/sh` fake binary (shebang + exec bit are no-ops on Windows).
#[cfg(unix)]
#[test]
fn mode_a_artifact_path_does_not_leak_into_name_or_templated_files() {
    use anodizer_core::config::TemplateFileConfig;
    // Generation binds ArtifactPath (= host binary path) and runs BEFORE the
    // per-target loop, which only re-binds ArtifactPath AFTER the archive
    // write. Without a per-call clear, the stale host path leaks into the
    // archive name_template and templated_files renders for the crate.
    // Regression: ArtifactPath was empty during this window at base.
    let tmp = TempDir::new().unwrap();
    let dist = tmp.path().join("dist");

    // Host binary with a DISTINCTIVE basename ("hostbin") so a leak is visible
    // in the rendered name / templated body; the recorded binary name stays
    // "myapp" (Binary is re-set per-target and must NOT be affected).
    let bin = tmp.path().join("hostbin");
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &bin,
        "#!/bin/sh\necho \"comp-$2\"\n",
    );

    // templated_files body echoes ArtifactPath — must render empty post-gen.
    let tpl = tmp.path().join("probe.tpl");
    fs::write(&tpl, "path=[{{ .ArtifactPath }}]\n").unwrap();

    let archive = anodizer_core::config::ArchiveConfig {
        // name_template embeds ArtifactPath: a leak would inject the host
        // path (containing "hostbin") into the archive filename.
        name_template: Some(
            "{{ .ProjectName }}{{ .ArtifactPath }}-{{ .Os }}-{{ .Arch }}".to_string(),
        ),
        formats: Some(vec!["tar.gz".to_string()]),
        completions: Some(CompletionsConfig {
            generate: Some("{{ .ArtifactPath }} completions {{ .Shell }}".to_string()),
            shells: Some(vec!["bash".to_string()]),
            dst: Some("completions/".to_string()),
            ..Default::default()
        }),
        templated_files: Some(vec![TemplateFileConfig {
            id: Some("probe".to_string()),
            src: tpl.to_string_lossy().to_string(),
            dst: "probe.txt".to_string(),
            mode: None,
            skip: None,
        }]),
        ..Default::default()
    };

    let mut ctx = host_completion_ctx(&tmp, &dist, archive, &bin);
    ArchiveStage.run(&mut ctx).unwrap();

    // 1. Archive name must NOT contain the host binary path (ArtifactPath
    //    rendered empty → stem is "myapp-linux-amd64").
    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 1);
    let stem = archives[0]
        .path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .to_string();
    assert!(
        !stem.contains("hostbin"),
        "ArtifactPath leaked into archive name: {stem}"
    );
    // Derive the host's os/arch tokens via the same `map_target` the archive
    // stage uses, so the expectation holds on any runner (not just
    // linux-amd64). With `{{ .ArtifactPath }}` cleared, the stem is
    // `myapp-{os}-{arch}`.
    let (os, arch) =
        anodizer_core::target::map_target(&anodizer_core::partial::detect_host_target().unwrap());
    assert_eq!(
        stem,
        format!("myapp-{os}-{arch}.tar.gz"),
        "name must render ArtifactPath empty"
    );

    // 2. templated_files body must render ArtifactPath empty (not host path).
    let entries = read_only_archive(&ctx);
    let body = entries.get("probe.txt").unwrap_or_else(|| {
        panic!(
            "missing probe.txt; have {:?}",
            entries.keys().collect::<Vec<_>>()
        )
    });
    assert_eq!(
        String::from_utf8_lossy(body),
        "path=[]\n",
        "ArtifactPath leaked into templated_files body (should be empty)"
    );
}

/// The per-crate "crate has no binaries" skip is a no-op the archive stage
/// emits once per binary-less workspace member (a library crate). In a
/// workspace of N such crates it would print N near-identical lines at
/// default verbosity, so it routes through
/// `log.skip_line(ctx.options.show_skipped, …)` — Debug by default (invisible
/// at Normal and Verbose), Status only under `--show-skipped`. These tests
/// test that visibility contract on the message the stage emits at `run.rs`.
mod no_binaries_skip_visibility {
    use anodizer_core::context::ContextOptions;
    use anodizer_core::log::{LogCapture, LogLevel, StageLogger, Verbosity};

    /// Drive the archive skip line at the given `show_skipped` and verbosity,
    /// returning the recorded `(level, message)` lines.
    fn capture_archive_skip(show_skipped: bool, verbosity: Verbosity) -> Vec<(LogLevel, String)> {
        let opts = ContextOptions {
            show_skipped,
            ..Default::default()
        };
        let log = StageLogger::new("archive", verbosity);
        let cap = LogCapture::new();
        let log = log.with_capture_handle(cap.clone());
        log.skip_line(
            opts.show_skipped,
            "skipped archive for crate lib-only — no binaries",
        );
        cap.all_messages()
    }

    #[test]
    fn no_binaries_skip_is_debug_level_by_default() {
        // Default (show_skipped=false, Normal): the per-crate no-binaries line
        // records at Debug, NOT Status, so a library-heavy workspace does not
        // emit one such line per member at default verbosity.
        let lines = capture_archive_skip(false, Verbosity::Normal);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].0, LogLevel::Debug, "{lines:?}");
        assert!(lines[0].1.contains("no binaries"), "{lines:?}");
        assert!(
            lines.iter().all(|(l, _)| *l != LogLevel::Status),
            "no-binaries skip must not record at Status by default: {lines:?}"
        );
    }

    #[test]
    fn no_binaries_skip_stays_debug_at_verbose() {
        // `-v` alone must NOT show the skip — it is per-crate no-op noise,
        // not subprocess detail; only `--show-skipped` promotes it.
        let lines = capture_archive_skip(false, Verbosity::Verbose);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].0, LogLevel::Debug, "{lines:?}");
    }

    #[test]
    fn no_binaries_skip_is_shown_with_show_skipped() {
        // --show-skipped forces the line back to Status for diagnosis.
        let lines = capture_archive_skip(true, Verbosity::Normal);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].0, LogLevel::Status, "{lines:?}");
    }
}

/// Collision detection over the paths ONE archive-stage pass produced, and
/// convergence over archives an earlier run left behind in `dist/`.
mod archive_name_guard {
    use super::*;
    use anodizer_core::config::{ArchiveConfig, CrateConfig, TemplateFileConfig, WorkspaceConfig};
    use anodizer_core::context::Context;
    use anodizer_core::log::{LogCapture, LogLevel};
    use anodizer_core::test_helpers::TestContextBuilder;

    const TARGETS: [&str; 2] = ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"];

    /// Build a stage-ready context: every crate in `crates` carries
    /// `archive_cfgs`, and one on-disk `Binary` artifact is registered per
    /// (crate, target). Returns the context; `tmp/dist` is the dist dir.
    fn build_ctx(
        tmp: &TempDir,
        crates: &[&str],
        archive_cfgs: &[ArchiveConfig],
        targets: &[&str],
        dry_run: bool,
        verbose: bool,
    ) -> Context {
        let root = tmp.path().join("root");
        fs::create_dir_all(&root).unwrap();
        let crate_cfgs: Vec<CrateConfig> =
            crates.iter().map(|n| crate_cfg(n, archive_cfgs)).collect();

        let mut ctx = TestContextBuilder::new()
            .project_name("proj")
            .tag("v1.0.0")
            .dist(tmp.path().join("dist"))
            .project_root(root.clone())
            .dry_run(dry_run)
            .verbose(verbose)
            .crates(crate_cfgs)
            .build();

        register_crate_binaries(&mut ctx, tmp, crates, targets);
        ctx
    }

    /// The per-crate-workspaces variant of [`build_ctx`]: the same crates and
    /// binaries, reached through `workspaces[]` rather than top-level
    /// `crates[]`, so the guard is exercised on the config shape a repo with
    /// independent release cadences actually uses.
    fn build_ctx_workspaces(
        tmp: &TempDir,
        workspaces: &[(&str, &[&str])],
        archive_cfgs: &[ArchiveConfig],
        targets: &[&str],
    ) -> Context {
        let root = tmp.path().join("root");
        fs::create_dir_all(&root).unwrap();
        let ws_cfgs: Vec<WorkspaceConfig> = workspaces
            .iter()
            .map(|(ws_name, members)| WorkspaceConfig {
                name: (*ws_name).to_string(),
                crates: members.iter().map(|n| crate_cfg(n, archive_cfgs)).collect(),
                ..Default::default()
            })
            .collect();

        let mut ctx = TestContextBuilder::new()
            .project_name("proj")
            .tag("v1.0.0")
            .dist(tmp.path().join("dist"))
            .project_root(root.clone())
            .workspaces(ws_cfgs)
            .build();

        let members: Vec<&str> = workspaces
            .iter()
            .flat_map(|(_, m)| m.iter().copied())
            .collect();
        register_crate_binaries(&mut ctx, tmp, &members, targets);
        ctx
    }

    fn crate_cfg(name: &str, archive_cfgs: &[ArchiveConfig]) -> CrateConfig {
        CrateConfig {
            name: name.to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            archives: ArchivesConfig::Configs(archive_cfgs.to_vec()),
            ..Default::default()
        }
    }

    /// Register one on-disk `Binary` artifact per (crate, target).
    fn register_crate_binaries(
        ctx: &mut Context,
        tmp: &TempDir,
        crates: &[&str],
        targets: &[&str],
    ) {
        for name in crates {
            for target in targets {
                let bin_dir = tmp.path().join(target);
                fs::create_dir_all(&bin_dir).unwrap();
                let bin_path = bin_dir.join(name);
                fs::write(&bin_path, format!("binary {name} {target}")).unwrap();
                ctx.artifacts.add(Artifact {
                    kind: ArtifactKind::Binary,
                    name: String::new(),
                    path: bin_path,
                    target: Some((*target).to_string()),
                    crate_name: (*name).to_string(),
                    metadata: HashMap::from([
                        ("binary".to_string(), (*name).to_string()),
                        ("id".to_string(), (*name).to_string()),
                    ]),
                    size: None,
                });
            }
        }
    }

    fn cfg(id: &str, name_template: Option<&str>, formats: &[&str]) -> ArchiveConfig {
        ArchiveConfig {
            id: Some(id.to_string()),
            name_template: name_template.map(str::to_string),
            formats: Some(formats.iter().map(|f| (*f).to_string()).collect()),
            ..Default::default()
        }
    }

    #[test]
    fn intra_run_archive_name_collision_still_bails() {
        // Two `archives:` entries whose shared constant template omits
        // `{{ Arch }}`: every (entry, target) pair renders one filename, so
        // one build target would silently overwrite another. That is a config
        // defect, not leftover state, and must stay a hard error.
        let tmp = TempDir::new().unwrap();
        let cfgs = [
            cfg("a", Some("{{ .ProjectName }}"), &["tar.gz"]),
            cfg("b", Some("{{ .ProjectName }}"), &["tar.gz"]),
        ];
        let mut ctx = build_ctx(&tmp, &["myapp"], &cfgs, &TARGETS, false, false);
        let err = ArchiveStage.run(&mut ctx).unwrap_err().to_string();
        assert!(err.contains("archives:"), "{err}");
        assert!(err.contains("crate 'myapp'"), "{err}");
        assert!(err.contains("more than once"), "{err}");
    }

    /// ONE `archives:` entry shipping two binaries on one target through a
    /// template with no `{{ .Binary }}`: the two outputs differ only by which
    /// binary they hold, so the remedy names `{{ .Binary }}` — never "give
    /// each config entry a distinct name", which cannot separate one entry.
    #[test]
    fn one_entry_two_binaries_on_one_target_advises_the_binary_var() {
        let tmp = TempDir::new().unwrap();
        let cfgs = [cfg(
            "default",
            Some("{{ .ProjectName }}_{{ .Os }}"),
            &["binary"],
        )];
        let target = "x86_64-unknown-linux-gnu";
        let mut ctx = build_ctx(&tmp, &["myapp"], &cfgs, &[target], false, false);
        let bin_path = tmp.path().join(target).join("myhelper");
        fs::write(&bin_path, format!("binary myhelper {target}")).unwrap();
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Binary,
            name: String::new(),
            path: bin_path,
            target: Some(target.to_string()),
            crate_name: "myapp".to_string(),
            metadata: HashMap::from([
                ("binary".to_string(), "myhelper".to_string()),
                ("id".to_string(), "myapp".to_string()),
            ]),
            size: None,
        });

        let err = ArchiveStage.run(&mut ctx).unwrap_err().to_string();
        assert!(err.contains("archives:"), "{err}");
        assert!(err.contains("crate 'myapp'"), "{err}");
        assert!(
            err.contains("add '{{ .Binary }}' to the `name_template`"),
            "{err}"
        );
        assert!(!err.contains("give each config entry"), "{err}");
    }

    /// Two `archives:` entries on one target render the same `.Binary`, so
    /// the remedy is a distinct `name_template` per entry instead.
    #[test]
    fn two_entries_one_binary_on_one_target_advise_distinct_templates() {
        let tmp = TempDir::new().unwrap();
        let cfgs = [
            cfg("a", Some("{{ .ProjectName }}_{{ .Os }}"), &["binary"]),
            cfg("b", Some("{{ .ProjectName }}_{{ .Os }}"), &["binary"]),
        ];
        let mut ctx = build_ctx(
            &tmp,
            &["myapp"],
            &cfgs,
            &["x86_64-unknown-linux-gnu"],
            false,
            false,
        );

        let err = ArchiveStage.run(&mut ctx).unwrap_err().to_string();
        assert!(
            err.contains("give each config entry a distinct `name_template`"),
            "{err}"
        );
        assert!(!err.contains("{{ .Binary }}"), "{err}");
    }

    #[test]
    fn stale_archive_from_prior_run_is_overwritten() {
        // The known-bugs shape: an earlier attempt left its archive in dist/.
        // A re-run must rebuild over it, not refuse — and must ship the bytes
        // it produced, never the stale ones.
        let tmp = TempDir::new().unwrap();
        let cfgs = [cfg("default", None, &["tar.gz"])];
        let mut ctx = build_ctx(
            &tmp,
            &["myapp"],
            &cfgs,
            &["x86_64-unknown-linux-gnu"],
            false,
            false,
        );
        let dist = ctx.config.dist.clone();
        fs::create_dir_all(&dist).unwrap();
        let stale = dist.join("proj_1.0.0_linux_amd64.tar.gz");
        fs::write(&stale, b"STALE").unwrap();

        ArchiveStage.run(&mut ctx).unwrap();

        let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
        assert_eq!(archives.len(), 1, "{archives:?}");
        assert_eq!(archives[0].path, stale, "{archives:?}");
        let bytes = fs::read(&stale).unwrap();
        assert_ne!(
            bytes.as_slice(),
            b"STALE",
            "stale bytes survived the re-run"
        );
        assert!(bytes.len() > 2, "empty archive: {} bytes", bytes.len());
        assert_eq!(
            &bytes[..2],
            b"\x1f\x8b",
            "not a gzip stream: {:?}",
            &bytes[..2]
        );
    }

    #[test]
    fn stale_archive_overwrite_logs_at_verbose() {
        // The overwrite is subprocess-grade internal detail, not a produced
        // artifact, so it belongs to the verbose register. `LogCapture`
        // records every level regardless of the logger's verbosity, so the
        // assertion is on the recorded LEVEL — which is exactly what decides
        // whether the line is printed at default verbosity.
        let tmp = TempDir::new().unwrap();
        let cfgs = [cfg("default", None, &["tar.gz"])];
        let mut ctx = build_ctx(
            &tmp,
            &["myapp"],
            &cfgs,
            &["x86_64-unknown-linux-gnu"],
            false,
            true,
        );
        let cap = LogCapture::new();
        ctx.with_log_capture(cap.clone());
        let dist = ctx.config.dist.clone();
        fs::create_dir_all(&dist).unwrap();
        fs::write(dist.join("proj_1.0.0_linux_amd64.tar.gz"), b"STALE").unwrap();

        ArchiveStage.run(&mut ctx).unwrap();

        let lines = cap.all_messages();
        let hit = lines
            .iter()
            .find(|(_, m)| {
                m == "replacing existing archive 'proj_1.0.0_linux_amd64.tar.gz' \
                      left by an earlier run"
            })
            .unwrap_or_else(|| panic!("no overwrite note recorded: {lines:?}"));
        assert_eq!(hit.0, LogLevel::Verbose, "{lines:?}");
        assert!(
            !lines
                .iter()
                .any(|(l, m)| *l == LogLevel::Status && m.contains("replacing existing archive")),
            "overwrite note must not reach the default-visible register: {lines:?}"
        );
    }

    #[test]
    fn dry_run_detects_intra_run_collision() {
        // A produced-path set works where the old filesystem probe could not:
        // nothing is written in a dry run, so the probe had to be disabled and
        // a name-template collision only ever showed up on a real release.
        let tmp = TempDir::new().unwrap();
        let cfgs = [
            cfg("a", Some("{{ .ProjectName }}"), &["tar.gz"]),
            cfg("b", Some("{{ .ProjectName }}"), &["tar.gz"]),
        ];
        let mut ctx = build_ctx(&tmp, &["myapp"], &cfgs, &TARGETS, true, false);
        let err = ArchiveStage.run(&mut ctx).unwrap_err().to_string();
        assert!(err.contains("more than once"), "{err}");
    }

    #[test]
    fn cross_crate_archive_name_collision_bails() {
        // The guard is run-scoped, not per-crate: two crates sharing a custom
        // template that references neither `{{ CrateName }}` nor
        // `{{ ProjectName }}` render one filename, and the second crate would
        // clobber the first.
        let tmp = TempDir::new().unwrap();
        let cfgs = [cfg("default", Some("shared_{{ .Os }}"), &["tar.gz"])];
        let mut ctx = build_ctx(
            &tmp,
            &["alpha", "beta"],
            &cfgs,
            &["x86_64-unknown-linux-gnu"],
            false,
            false,
        );
        let err = ArchiveStage.run(&mut ctx).unwrap_err().to_string();
        assert!(err.contains("shared_linux.tar.gz"), "{err}");
        assert!(err.contains("more than once"), "{err}");
    }

    #[test]
    fn binary_format_names_each_binary_by_template() {
        // `format: binary` emits ONE output per binary, named by rendering the
        // name template with that binary's `.Binary` — so two binaries across
        // two targets end up at four distinct paths in dist/ instead of two
        // basename copies clobbering each other.
        let tmp = TempDir::new().unwrap();
        let cfgs = [cfg("default", None, &["binary"])];
        let mut ctx = build_ctx(&tmp, &["myapp"], &cfgs, &TARGETS, false, false);
        // A second binary for the same crate on both targets.
        for target in TARGETS {
            let bin_path = tmp.path().join(target).join("myhelper");
            fs::write(&bin_path, format!("binary myhelper {target}")).unwrap();
            ctx.artifacts.add(Artifact {
                kind: ArtifactKind::Binary,
                name: String::new(),
                path: bin_path,
                target: Some(target.to_string()),
                crate_name: "myapp".to_string(),
                metadata: HashMap::from([
                    ("binary".to_string(), "myhelper".to_string()),
                    ("id".to_string(), "myapp".to_string()),
                ]),
                size: None,
            });
        }

        ArchiveStage.run(&mut ctx).unwrap();

        let bins = ctx.artifacts.by_kind(ArtifactKind::UploadableBinary);
        assert_eq!(bins.len(), 4, "{bins:?}");
        let mut names: Vec<String> = bins
            .iter()
            .map(|b| b.path.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "myapp_1.0.0_linux_amd64",
                "myapp_1.0.0_linux_arm64",
                "myhelper_1.0.0_linux_amd64",
                "myhelper_1.0.0_linux_arm64",
            ],
            "{bins:?}"
        );
        for b in &bins {
            assert_eq!(
                b.name,
                b.path.file_name().unwrap().to_string_lossy(),
                "artifact name must be the rendered stem: {b:?}"
            );
            let bin_name = b.metadata.get("binary").unwrap();
            let target = b.target.as_deref().unwrap();
            assert_eq!(
                fs::read(&b.path).unwrap(),
                format!("binary {bin_name} {target}").into_bytes(),
                "{b:?}"
            );
        }
    }

    #[test]
    fn binary_format_ignores_extra_files_at_verbose() {
        // A raw binary has no container, so `files:` and the auto-included
        // LICENSE/README/CHANGELOG never travel with it. The drop is noted
        // once per (config, target) in the verbose register.
        let tmp = TempDir::new().unwrap();
        let mut c = cfg("default", None, &["binary"]);
        c.files = Some(vec![anodizer_core::config::ArchiveFileSpec::Glob(
            tmp.path()
                .join("root")
                .join("LICENSE")
                .to_string_lossy()
                .to_string(),
        )]);
        let mut ctx = build_ctx(
            &tmp,
            &["myapp"],
            &[c],
            &["x86_64-unknown-linux-gnu"],
            false,
            true,
        );
        fs::write(tmp.path().join("root").join("LICENSE"), b"MIT").unwrap();
        let cap = LogCapture::new();
        ctx.with_log_capture(cap.clone());
        let dist = ctx.config.dist.clone();

        ArchiveStage.run(&mut ctx).unwrap();

        assert!(
            !dist.join("LICENSE").exists(),
            "binary format must not copy extra files into dist/"
        );
        let lines = cap.all_messages();
        let hit = lines
            .iter()
            .find(|(_, m)| {
                m == "binary format ignores the files: entries for crate 'myapp' \
                      target 'x86_64-unknown-linux-gnu'"
            })
            .unwrap_or_else(|| panic!("no ignored-extras note recorded: {lines:?}"));
        assert_eq!(hit.0, LogLevel::Verbose, "{lines:?}");
        assert!(
            !lines
                .iter()
                .any(|(l, m)| *l == LogLevel::Status && m.contains("binary format ignores")),
            "ignored-extras note must not reach the default-visible register: {lines:?}"
        );
    }

    #[test]
    fn meta_archive_under_binary_format_produces_nothing() {
        // A meta archive holds only extra files, and `binary` carries none, so
        // the pair produces no artifact at all. Tested because the outcome is
        // an empty dist/ and the run carries on without an error.
        let tmp = TempDir::new().unwrap();
        let mut c = cfg("default", None, &["binary"]);
        c.meta = Some(true);
        c.files = Some(vec![anodizer_core::config::ArchiveFileSpec::Glob(
            tmp.path()
                .join("root")
                .join("LICENSE")
                .to_string_lossy()
                .to_string(),
        )]);
        let mut ctx = build_ctx(
            &tmp,
            &["myapp"],
            &[c],
            &["x86_64-unknown-linux-gnu"],
            false,
            false,
        );
        fs::write(tmp.path().join("root").join("LICENSE"), b"MIT").unwrap();
        let cap = LogCapture::new();
        ctx.with_log_capture(cap.clone());
        let dist = ctx.config.dist.clone();

        ArchiveStage.run(&mut ctx).unwrap();

        assert!(
            ctx.artifacts
                .by_kind(ArtifactKind::UploadableBinary)
                .is_empty()
        );
        assert!(ctx.artifacts.by_kind(ArtifactKind::Archive).is_empty());
        let lines = cap.all_messages();
        assert!(
            lines.iter().any(|(l, m)| *l == LogLevel::Status
                && m == "skipped archive for myapp/unknown — meta archive under \
                         format: binary carries no binaries"),
            "{lines:?}"
        );
        let left_in_dist: Vec<String> = fs::read_dir(&dist)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            left_in_dist.is_empty(),
            "a meta binary-format entry must leave dist/ untouched, found {left_in_dist:?}"
        );
    }

    #[test]
    fn binary_format_mixed_with_archive_format_counts_ignored_extras() {
        // A target producing `binary` AND a container format DOES resolve its
        // extras (the container packs them), so the binary output reports how
        // many it dropped rather than naming the config key.
        let tmp = TempDir::new().unwrap();
        let mut c = cfg("default", None, &["binary", "tar.gz"]);
        c.files = Some(vec![anodizer_core::config::ArchiveFileSpec::Glob(
            tmp.path()
                .join("root")
                .join("LICENSE")
                .to_string_lossy()
                .to_string(),
        )]);
        let mut ctx = build_ctx(
            &tmp,
            &["myapp"],
            &[c],
            &["x86_64-unknown-linux-gnu"],
            false,
            true,
        );
        fs::write(tmp.path().join("root").join("LICENSE"), b"MIT").unwrap();
        let cap = LogCapture::new();
        ctx.with_log_capture(cap.clone());

        ArchiveStage.run(&mut ctx).unwrap();

        let lines = cap.all_messages();
        assert!(
            lines.iter().any(|(l, m)| *l == LogLevel::Verbose
                && m == "binary format ignores 1 extra file for crate 'myapp' \
                         target 'x86_64-unknown-linux-gnu'"),
            "{lines:?}"
        );
    }

    #[test]
    fn strict_binary_only_target_ignores_unmatched_files() {
        // `--strict` fails a literal `files:` entry that matches nothing — but
        // a binary-only target never packs one, so resolving them at all would
        // fail a release over files it was always going to discard.
        let tmp = TempDir::new().unwrap();
        let mut c = cfg("default", None, &["binary"]);
        c.files = Some(vec![anodizer_core::config::ArchiveFileSpec::Glob(
            tmp.path()
                .join("root")
                .join("NOTICE")
                .to_string_lossy()
                .to_string(),
        )]);
        let mut ctx = build_ctx(
            &tmp,
            &["myapp"],
            &[c],
            &["x86_64-unknown-linux-gnu"],
            false,
            false,
        );
        ctx.options.strict = true;

        ArchiveStage
            .run(&mut ctx)
            .expect("a binary-only target must not resolve files: under --strict");

        let bins = ctx.artifacts.by_kind(ArtifactKind::UploadableBinary);
        assert_eq!(bins.len(), 1, "{bins:?}");
        assert!(bins[0].path.exists(), "{bins:?}");
    }

    #[test]
    fn binary_stale_output_from_prior_run_is_overwritten() {
        // The resume shape for `format: binary`: a per-binary destination an
        // earlier attempt already wrote is rebuilt, not refused.
        let tmp = TempDir::new().unwrap();
        let cfgs = [cfg("default", None, &["binary"])];
        let mut ctx = build_ctx(
            &tmp,
            &["myapp"],
            &cfgs,
            &["x86_64-unknown-linux-gnu"],
            false,
            true,
        );
        let cap = LogCapture::new();
        ctx.with_log_capture(cap.clone());
        let dist = ctx.config.dist.clone();
        fs::create_dir_all(&dist).unwrap();
        let stale = dist.join("myapp_1.0.0_linux_amd64");
        fs::write(&stale, b"STALE").unwrap();

        ArchiveStage.run(&mut ctx).unwrap();

        assert_eq!(
            fs::read(&stale).unwrap(),
            b"binary myapp x86_64-unknown-linux-gnu"
        );
        let lines = cap.all_messages();
        assert!(
            lines.iter().any(|(l, m)| *l == LogLevel::Verbose
                && m == "replacing existing binary 'myapp_1.0.0_linux_amd64' \
                         left by an earlier run"),
            "{lines:?}"
        );
    }

    #[test]
    fn binary_format_dry_run_writes_nothing() {
        // A dry run still names and registers every binary output — it just
        // does not copy one.
        let tmp = TempDir::new().unwrap();
        let cfgs = [cfg("default", None, &["binary"])];
        let mut ctx = build_ctx(
            &tmp,
            &["myapp"],
            &cfgs,
            &["x86_64-unknown-linux-gnu"],
            true,
            false,
        );
        let cap = LogCapture::new();
        ctx.with_log_capture(cap.clone());
        let dist = ctx.config.dist.clone();

        ArchiveStage.run(&mut ctx).unwrap();

        let bins = ctx.artifacts.by_kind(ArtifactKind::UploadableBinary);
        assert_eq!(bins.len(), 1, "{bins:?}");
        assert_eq!(bins[0].path, dist.join("myapp_1.0.0_linux_amd64"));
        assert!(!bins[0].path.exists(), "dry run must copy nothing");
        // The registered artifact path is normalised to `/`, the message
        // prints the destination as joined, so the expectation is built from
        // the same join.
        let expected = format!(
            "(dry-run) would create {}",
            dist.join("myapp_1.0.0_linux_amd64").display()
        );
        let lines = cap.all_messages();
        assert!(
            lines
                .iter()
                .any(|(l, m)| *l == LogLevel::Status && m == &expected),
            "expected {expected:?} got {lines:?}"
        );
    }

    /// A dry run renders every archive's templated files, completions and
    /// man pages and writes none of them into dist, in every config mode; the
    /// same config run for real packs all three, so the dry run is reaching
    /// each writer.
    #[test]
    fn a_dry_run_stages_no_archive_aux_file_into_dist_in_every_config_mode() {
        use anodizer_core::config::{CompletionsConfig, ManpagesConfig, TemplateFileConfig};
        use anodizer_core::context::ContextOptions;
        use anodizer_core::test_helpers::tag_families::{
            SCOPE_MODES, scope_mode_config, scope_mode_ctx, two_family_repo,
        };
        let host = anodizer_core::partial::detect_host_target().unwrap();
        for mode in SCOPE_MODES {
            for dry_run in [true, false] {
                let repo = two_family_repo();
                let inputs = TempDir::new().unwrap();
                let readme = inputs.path().join("README.tpl");
                fs::write(&readme, "{{ .CrateName }} {{ .Version }}").unwrap();
                fs::write(inputs.path().join("app.bash"), "complete").unwrap();
                fs::write(inputs.path().join("app.1"), ".TH APP 1").unwrap();
                let glob = |name: &str| inputs.path().join(name).to_string_lossy().into_owned();
                let mut config = scope_mode_config(mode, |c| {
                    c.archives = ArchivesConfig::Configs(vec![ArchiveConfig {
                        name_template: Some(
                            "{{ .CrateName }}_{{ .Version }}_{{ .Os }}_{{ .Arch }}".to_string(),
                        ),
                        formats: Some(vec!["tar.gz".to_string()]),
                        templated_files: Some(vec![TemplateFileConfig {
                            src: readme.to_string_lossy().into_owned(),
                            dst: "README.txt".to_string(),
                            ..Default::default()
                        }]),
                        completions: Some(CompletionsConfig {
                            copy: Some(glob("*.bash")),
                            ..Default::default()
                        }),
                        manpages: Some(ManpagesConfig {
                            generate: Some("echo man".to_string()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }]);
                });
                let dist = repo.path().join("dist");
                config.dist = dist.clone();
                let options = ContextOptions {
                    dry_run,
                    ..Default::default()
                };
                let mut ctx = scope_mode_ctx(repo.path(), config, options);
                let crates: Vec<String> =
                    ctx.config.crates.iter().map(|c| c.name.clone()).collect();
                let names: Vec<&str> = crates.iter().map(String::as_str).collect();
                register_crate_binaries(&mut ctx, &inputs, &names, &[host.as_str()]);

                ArchiveStage.run(&mut ctx).expect(mode);

                assert_eq!(
                    ctx.artifacts.by_kind(ArtifactKind::Archive).len(),
                    crates.len(),
                    "{mode}"
                );
                if dry_run {
                    assert!(
                        !dist.exists(),
                        "{mode}: a dry run wrote into {}",
                        dist.display()
                    );
                } else {
                    for archive in ctx.artifacts.by_kind(ArtifactKind::Archive) {
                        let file = File::open(&archive.path).unwrap();
                        let entries = super::read_tar_entries(tar::Archive::new(
                            flate2::read::GzDecoder::new(file),
                        ));
                        for packed in ["README.txt", "app.bash", ".1"] {
                            assert!(
                                entries.keys().any(|k| k.ends_with(packed)),
                                "{mode}: {packed} not packed in {}: {:?}",
                                archive.path.display(),
                                entries.keys()
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn binary_format_cross_crate_collision_bails() {
        // The guard is run-scoped for binary outputs too: two crates sharing a
        // template that names neither the crate nor the binary render one
        // dist/ path, and the second crate would clobber the first.
        let tmp = TempDir::new().unwrap();
        let cfgs = [cfg("default", Some("shared_{{ .Os }}"), &["binary"])];
        let mut ctx = build_ctx(
            &tmp,
            &["alpha", "beta"],
            &cfgs,
            &["x86_64-unknown-linux-gnu"],
            false,
            false,
        );
        let err = ArchiveStage.run(&mut ctx).unwrap_err().to_string();
        assert!(err.contains("shared_linux"), "{err}");
        assert!(err.contains("more than once"), "{err}");
    }

    #[test]
    fn binary_format_windows_multi_bin_keeps_single_exe_suffix() {
        // Windows outputs keep the executable suffix, and a custom template
        // that already ends in `.exe` must not gain a second one.
        let tmp = TempDir::new().unwrap();
        let target = "x86_64-pc-windows-msvc";
        let cfgs = [cfg("default", Some("{{ .Binary }}_win.exe"), &["binary"])];
        let mut ctx = build_ctx(&tmp, &["myapp"], &cfgs, &[target], false, false);
        let bin_path = tmp.path().join(target).join("myhelper");
        fs::write(&bin_path, format!("binary myhelper {target}")).unwrap();
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Binary,
            name: String::new(),
            path: bin_path,
            target: Some(target.to_string()),
            crate_name: "myapp".to_string(),
            metadata: HashMap::from([
                ("binary".to_string(), "myhelper".to_string()),
                ("id".to_string(), "myapp".to_string()),
            ]),
            size: None,
        });

        ArchiveStage.run(&mut ctx).unwrap();

        let mut names: Vec<String> = ctx
            .artifacts
            .by_kind(ArtifactKind::UploadableBinary)
            .iter()
            .map(|b| b.path.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        names.sort();
        assert_eq!(names, vec!["myapp_win.exe", "myhelper_win.exe"]);
    }

    #[test]
    fn binary_without_binary_metadata_falls_back_to_its_file_name() {
        // A build artifact missing `metadata["binary"]` must still name its own
        // output. Without the fallback the template var keeps the PREVIOUS
        // binary's value and the two outputs collide.
        let tmp = TempDir::new().unwrap();
        let target = "x86_64-unknown-linux-gnu";
        let cfgs = [cfg("default", None, &["binary"])];
        let mut ctx = build_ctx(&tmp, &["myapp"], &cfgs, &[target], false, false);
        let bin_path = tmp.path().join(target).join("myhelper");
        fs::write(&bin_path, b"helper").unwrap();
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Binary,
            name: String::new(),
            path: bin_path,
            target: Some(target.to_string()),
            crate_name: "myapp".to_string(),
            metadata: HashMap::from([("id".to_string(), "myapp".to_string())]),
            size: None,
        });

        ArchiveStage.run(&mut ctx).unwrap();

        let mut names: Vec<String> = ctx
            .artifacts
            .by_kind(ArtifactKind::UploadableBinary)
            .iter()
            .map(|b| b.path.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec!["myapp_1.0.0_linux_amd64", "myhelper_1.0.0_linux_amd64"]
        );

        let helper = ctx
            .artifacts
            .by_kind(ArtifactKind::UploadableBinary)
            .into_iter()
            .find(|b| b.name == "myhelper_1.0.0_linux_amd64")
            .unwrap_or_else(|| panic!("helper artifact missing"));
        assert_eq!(
            helper.metadata.get("binary").map(String::as_str),
            Some("myhelper"),
            "fallback-named binary must carry the same `binary` metadata \
             downstream stages read off every other binary: {:?}",
            helper.metadata
        );
    }

    #[test]
    fn binary_format_names_each_binary_by_template_per_crate() {
        // The per-crate-workspaces shape: each crate's binary is named from
        // its own `.Binary`, so two workspace members across two targets end up
        // at four distinct dist/ paths — the same contract the top-level
        // `crates:` shape gets, on the config layout that reaches the stage
        // through `workspaces[]`.
        let tmp = TempDir::new().unwrap();
        let cfgs = [cfg("default", None, &["binary"])];
        let mut ctx = build_ctx_workspaces(
            &tmp,
            &[("alpha-ws", &["alpha"]), ("beta-ws", &["beta"])],
            &cfgs,
            &TARGETS,
        );

        ArchiveStage.run(&mut ctx).unwrap();

        let mut names: Vec<String> = ctx
            .artifacts
            .by_kind(ArtifactKind::UploadableBinary)
            .iter()
            .map(|b| b.path.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "alpha_1.0.0_linux_amd64",
                "alpha_1.0.0_linux_arm64",
                "beta_1.0.0_linux_amd64",
                "beta_1.0.0_linux_arm64",
            ]
        );
        for name in &names {
            assert!(ctx.config.dist.join(name).exists(), "missing {name}");
        }
    }

    #[test]
    fn binary_format_collision_across_workspace_crates_bails() {
        // The guard spans the whole run, workspaces included: two crates in
        // SEPARATE workspaces sharing a template that names neither the crate
        // nor the binary render one dist/ path, and the second would clobber
        // the first.
        let tmp = TempDir::new().unwrap();
        let cfgs = [cfg("default", Some("shared_{{ .Os }}"), &["binary"])];
        let mut ctx = build_ctx_workspaces(
            &tmp,
            &[("alpha-ws", &["alpha"]), ("beta-ws", &["beta"])],
            &cfgs,
            &["x86_64-unknown-linux-gnu"],
        );
        let err = ArchiveStage.run(&mut ctx).unwrap_err().to_string();
        assert!(err.contains("shared_linux"), "{err}");
        assert!(err.contains("more than once"), "{err}");
    }

    #[test]
    fn binaries_filter_matches_a_fallback_named_binary() {
        // A `binaries:` entry is written against the name the user SEES —
        // the file name when the build stage recorded no metadata. Matching
        // a missing key as "" dropped the binary and skipped the target with
        // no diagnostic at all.
        let tmp = TempDir::new().unwrap();
        let target = "x86_64-unknown-linux-gnu";
        let mut filtered = cfg("default", None, &["binary"]);
        filtered.binaries = Some(vec!["myhelper".to_string()]);
        let mut ctx = build_ctx(&tmp, &["myapp"], &[filtered], &[target], false, false);
        let bin_path = tmp.path().join(target).join("myhelper");
        fs::write(&bin_path, b"helper").unwrap();
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Binary,
            name: String::new(),
            path: bin_path,
            target: Some(target.to_string()),
            crate_name: "myapp".to_string(),
            metadata: HashMap::from([("id".to_string(), "myapp".to_string())]),
            size: None,
        });

        ArchiveStage.run(&mut ctx).unwrap();

        let names: Vec<String> = ctx
            .artifacts
            .by_kind(ArtifactKind::UploadableBinary)
            .iter()
            .map(|b| b.path.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["myhelper_1.0.0_linux_amd64"]);
    }

    #[test]
    fn missing_binary_bail_names_the_file_name() {
        // The diagnostic must name the same thing every other message names.
        // Falling back to the crate name told the operator to look for
        // 'myapp' when the missing file is 'myhelper'.
        let tmp = TempDir::new().unwrap();
        let target = "x86_64-unknown-linux-gnu";
        let cfgs = [cfg("default", None, &["tar.gz"])];
        let mut ctx = build_ctx(&tmp, &["myapp"], &cfgs, &[target], false, false);
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Binary,
            name: String::new(),
            path: tmp.path().join(target).join("myhelper"),
            target: Some(target.to_string()),
            crate_name: "myapp".to_string(),
            metadata: HashMap::from([("id".to_string(), "myapp".to_string())]),
            size: None,
        });

        let err = ArchiveStage.run(&mut ctx).unwrap_err().to_string();
        assert!(
            err.contains("binary artifact missing: myhelper"),
            "bail must name the binary by its file name: {err}"
        );
    }

    #[test]
    fn binary_only_target_skips_templated_files() {
        // A binary-only target packs no entries, so its templated_files are
        // never read — rendering them anyway staged scratch files in dist/ and
        // let a template that cannot render fail the release over a file the
        // format discards. The same entry under a real archive format must
        // still fail: there the rendered file IS packed.
        let tmp = TempDir::new().unwrap();
        let target = "x86_64-unknown-linux-gnu";
        let tmpl = tmp.path().join("notes.tmpl");
        fs::write(&tmpl, "{{ NoSuchVar }}\n").unwrap();
        let templated = vec![TemplateFileConfig {
            src: tmpl.to_string_lossy().to_string(),
            dst: "notes.txt".to_string(),
            ..Default::default()
        }];

        let mut binary_cfg = cfg("default", None, &["binary"]);
        binary_cfg.templated_files = Some(templated.clone());
        let mut ctx = build_ctx(&tmp, &["myapp"], &[binary_cfg], &[target], false, false);
        let dist = ctx.config.dist.clone();
        // A FILE where the staging tree would go: the renderer's
        // create_dir_all cannot succeed over it, so a clean run proves the
        // renderer never ran. The stage removes the tree at the end of every
        // run, which makes its post-run absence prove nothing.
        fs::create_dir_all(&dist).unwrap();
        fs::write(
            dist.join(crate::run::ARCHIVE_TEMPLATED_STAGING_DIR),
            b"blocked",
        )
        .unwrap();

        ArchiveStage.run(&mut ctx).unwrap();
        assert!(
            dist.join("myapp_1.0.0_linux_amd64").exists(),
            "binary output missing: {:?}",
            fs::read_dir(&dist).unwrap().flatten().collect::<Vec<_>>()
        );

        let tmp2 = TempDir::new().unwrap();
        let mut tar_cfg = cfg("default", None, &["tar.gz"]);
        tar_cfg.templated_files = Some(templated);
        let mut ctx2 = build_ctx(&tmp2, &["myapp"], &[tar_cfg], &[target], false, false);
        let err = ArchiveStage.run(&mut ctx2).unwrap_err().to_string();
        assert!(err.contains("templated_files"), "{err}");
    }

    #[test]
    fn archive_stem_binary_var_falls_back_to_file_name() {
        // The `.Binary` var backing the ARCHIVE stem needs the same fallback
        // as the per-binary outputs: targets are visited in sorted order, so a
        // binary with no `binary` metadata would otherwise render the stem of
        // whichever target was processed before it.
        let tmp = TempDir::new().unwrap();
        let first = "aarch64-unknown-linux-gnu";
        let second = "x86_64-unknown-linux-gnu";
        let cfgs = [cfg(
            "default",
            Some("{{ .Binary }}_{{ .Arch }}"),
            &["tar.gz"],
        )];
        let mut ctx = build_ctx(&tmp, &["myapp"], &cfgs, &[first], false, false);
        let bin_dir = tmp.path().join(second);
        fs::create_dir_all(&bin_dir).unwrap();
        let bin_path = bin_dir.join("myhelper");
        fs::write(&bin_path, b"helper").unwrap();
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Binary,
            name: String::new(),
            path: bin_path,
            target: Some(second.to_string()),
            crate_name: "myapp".to_string(),
            metadata: HashMap::from([("id".to_string(), "myapp".to_string())]),
            size: None,
        });

        ArchiveStage.run(&mut ctx).unwrap();

        let mut names: Vec<String> = ctx
            .artifacts
            .by_kind(ArtifactKind::Archive)
            .iter()
            .map(|a| a.path.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        names.sort();
        assert_eq!(names, vec!["myapp_arm64.tar.gz", "myhelper_amd64.tar.gz"]);
    }

    #[test]
    fn empty_per_binary_stem_bails() {
        // An empty stem resolves to the dist directory itself. The default
        // binary template cannot render empty, so this guards a custom one;
        // driven directly because the per-target stem guard fires first
        // whenever the custom template is what the archive stem uses too.
        let tmp = TempDir::new().unwrap();
        let cfgs = [cfg("default", None, &["binary"])];
        let mut ctx = build_ctx(
            &tmp,
            &["myapp"],
            &cfgs,
            &["x86_64-unknown-linux-gnu"],
            false,
            false,
        );
        ctx.template_vars_mut().set("Version", "");
        let bin = Artifact {
            kind: ArtifactKind::Binary,
            name: String::new(),
            path: tmp.path().join("myapp"),
            target: Some("x86_64-unknown-linux-gnu".to_string()),
            crate_name: "myapp".to_string(),
            metadata: HashMap::from([("binary".to_string(), "myapp".to_string())]),
            size: None,
        };
        let err = crate::run_helpers::render_binary_outputs(
            &mut ctx,
            &[&bin],
            "{{ .Version }}",
            Path::new("dist"),
            "myapp",
            "x86_64-unknown-linux-gnu",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("empty stem for binary 'myapp'"), "{err}");
    }

    #[test]
    fn multi_binary_entry_with_a_binary_less_template_bails() {
        // The escape hatch the docs offer -- keep the old asset name with an
        // explicit name_template -- only holds for an entry shipping ONE
        // binary. Two binaries through a template carrying no `.Binary`
        // render one path, and the second would overwrite the first.
        let tmp = TempDir::new().unwrap();
        let target = "x86_64-unknown-linux-gnu";
        let cfgs = [cfg(
            "default",
            Some("{{ .ProjectName }}_{{ .Os }}"),
            &["binary"],
        )];
        let mut ctx = build_ctx(&tmp, &["myapp"], &cfgs, &[target], false, false);
        let bin_path = tmp.path().join(target).join("myhelper");
        fs::write(&bin_path, b"helper").unwrap();
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Binary,
            name: String::new(),
            path: bin_path,
            target: Some(target.to_string()),
            crate_name: "myapp".to_string(),
            metadata: HashMap::from([
                ("binary".to_string(), "myhelper".to_string()),
                ("id".to_string(), "myapp".to_string()),
            ]),
            size: None,
        });

        let err = ArchiveStage.run(&mut ctx).unwrap_err().to_string();
        assert!(
            err.contains("rendered the same binary 'proj_linux'"),
            "{err}"
        );
        assert!(err.contains("more than once"), "{err}");
        // Both binaries come from one target: the only variable that
        // separates them is `.Binary`, and `.Arch` would be a false lead.
        assert!(err.contains("{{ .Binary }}"), "{err}");
        assert!(!err.contains("{{ .Arch }}'"), "{err}");
        // The refusal happens before any binary is written: the first
        // binary must not sit in dist/ under the contested name.
        let dist = tmp.path().join("dist");
        assert!(
            !dist.join("proj_linux").exists(),
            "refused entry left a half-result in dist/: {:?}",
            fs::read_dir(&dist)
                .map(|d| d
                    .filter_map(|e| e.ok().map(|e| e.file_name()))
                    .collect::<Vec<_>>())
                .unwrap_or_default()
        );
    }

    #[test]
    fn binary_format_collision_across_targets_bails() {
        // A custom `name_template` carrying neither `{{ Os }}` nor
        // `{{ Arch }}` renders one dist/ path for every target, so the second
        // target's binary would silently overwrite the first's.
        let tmp = TempDir::new().unwrap();
        let cfgs = [cfg("default", Some("{{ .Binary }}"), &["binary"])];
        let mut ctx = build_ctx(&tmp, &["myapp"], &cfgs, &TARGETS, false, false);
        let err = ArchiveStage.run(&mut ctx).unwrap_err().to_string();
        assert!(err.contains("archives:"), "{err}");
        assert!(err.contains("more than once"), "{err}");
        // Across targets the remedy is an architecture variable, never
        // `.Binary` (the template already carries it).
        assert!(err.contains("add '{{ .Arch }}'"), "{err}");
        assert!(!err.contains("add '{{ .Binary }}'"), "{err}");
    }
    /// Every regular file under `dir`, recursively, sorted — what a refused
    /// run leaves behind in dist/.
    fn files_under(dir: &Path) -> Vec<PathBuf> {
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            let Ok(rd) = fs::read_dir(dir) else { return };
            for entry in rd.flatten() {
                let p = entry.path();
                if p.is_dir() {
                    walk(&p, out);
                } else {
                    out.push(p);
                }
            }
        }
        let mut out = Vec::new();
        walk(dir, &mut out);
        out.sort();
        out
    }

    #[test]
    fn cross_target_refusal_leaves_nothing_in_dist() {
        // One crate, two targets that share OS and arch (gnu + musl) under a
        // template naming only `.Os`/`.Arch`: the second target's output
        // collides with the first. The refusal must come before the first
        // copy — a run that wrote target one and then refused would leave a
        // half-populated dist/ the retry then trips over.
        let tmp = TempDir::new().unwrap();
        let cfgs = [cfg(
            "default",
            Some("{{ .Binary }}_{{ .Os }}_{{ .Arch }}"),
            &["binary"],
        )];
        let mut ctx = build_ctx(
            &tmp,
            &["myapp"],
            &cfgs,
            &["x86_64-unknown-linux-gnu", "x86_64-unknown-linux-musl"],
            false,
            false,
        );
        let err = ArchiveStage.run(&mut ctx).unwrap_err().to_string();
        assert!(err.contains("myapp_linux_amd64"), "{err}");
        assert!(err.contains("{{ .Target }}"), "{err}");
        assert_eq!(files_under(&tmp.path().join("dist")), Vec::<PathBuf>::new());
    }

    #[test]
    fn same_crate_two_binaries_refusal_leaves_nothing_in_dist() {
        // The single-crate shape: two binaries of one crate under a `binary`
        // template that names neither, so both render one path.
        let tmp = TempDir::new().unwrap();
        let cfgs = [cfg(
            "default",
            Some("{{ .ProjectName }}_{{ .Os }}"),
            &["binary"],
        )];
        let mut ctx = build_ctx(
            &tmp,
            &["myapp"],
            &cfgs,
            &["x86_64-unknown-linux-gnu"],
            false,
            false,
        );
        // A second binary of the same crate on the same target.
        let helper = tmp.path().join("x86_64-unknown-linux-gnu").join("myhelper");
        fs::write(&helper, "binary myhelper").unwrap();
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Binary,
            name: String::new(),
            path: helper,
            target: Some("x86_64-unknown-linux-gnu".to_string()),
            crate_name: "myapp".to_string(),
            metadata: HashMap::from([
                ("binary".to_string(), "myhelper".to_string()),
                ("id".to_string(), "myhelper".to_string()),
            ]),
            size: None,
        });
        let err = ArchiveStage.run(&mut ctx).unwrap_err().to_string();
        assert!(err.contains("proj_linux"), "{err}");
        assert!(err.contains("{{ .Binary }}"), "{err}");
        assert_eq!(files_under(&tmp.path().join("dist")), Vec::<PathBuf>::new());
    }

    #[test]
    fn lockstep_cross_crate_refusal_leaves_nothing_in_dist() {
        // Two top-level crates (the lockstep shape) under `shared_{{ .Os }}`:
        // crate two's only output collides with crate one's. Planning the
        // whole run before writing means crate one's archive is never copied.
        let tmp = TempDir::new().unwrap();
        let cfgs = [cfg("default", Some("shared_{{ .Os }}"), &["tar.gz"])];
        let mut ctx = build_ctx(
            &tmp,
            &["alpha", "beta"],
            &cfgs,
            &["x86_64-unknown-linux-gnu"],
            false,
            false,
        );
        let err = ArchiveStage.run(&mut ctx).unwrap_err().to_string();
        assert!(err.contains("shared_linux.tar.gz"), "{err}");
        assert!(err.contains("{{ .CrateName }}"), "{err}");
        assert_eq!(files_under(&tmp.path().join("dist")), Vec::<PathBuf>::new());
    }

    #[test]
    fn per_crate_cross_crate_refusal_leaves_nothing_in_dist() {
        // The same collision reached through `workspaces[]` (independent
        // cadences): the guard and the plan-before-write order both span
        // workspaces, so the first workspace's output is never copied.
        let tmp = TempDir::new().unwrap();
        let cfgs = [cfg("default", Some("shared_{{ .Os }}"), &["binary"])];
        let mut ctx = build_ctx_workspaces(
            &tmp,
            &[("alpha-ws", &["alpha"]), ("beta-ws", &["beta"])],
            &cfgs,
            &["x86_64-unknown-linux-gnu"],
        );
        let err = ArchiveStage.run(&mut ctx).unwrap_err().to_string();
        assert!(err.contains("shared_linux"), "{err}");
        assert!(err.contains("{{ .CrateName }}"), "{err}");
        assert_eq!(files_under(&tmp.path().join("dist")), Vec::<PathBuf>::new());
    }

    #[test]
    fn cross_crate_advice_followed_verbatim_succeeds() {
        // The remedy for the cross-crate row is `{{ .CrateName }}`; adding
        // it to the same template must turn the refusal into a run that
        // ships one output per crate.
        let tmp = TempDir::new().unwrap();
        let cfgs = [cfg(
            "default",
            Some("shared_{{ .CrateName }}_{{ .Os }}"),
            &["binary"],
        )];
        let mut ctx = build_ctx(
            &tmp,
            &["alpha", "beta"],
            &cfgs,
            &["x86_64-unknown-linux-gnu"],
            false,
            false,
        );
        ArchiveStage.run(&mut ctx).unwrap();
        let dist = tmp.path().join("dist");
        assert_eq!(
            files_under(&dist),
            vec![
                dist.join("shared_alpha_linux"),
                dist.join("shared_beta_linux")
            ]
        );
    }
}

/// One read policy for a binary's name across the workspace:
/// `Artifact::binary_name`. This stage never reads the metadata key itself,
/// so a build artifact missing the key is named by its file name everywhere
/// instead of by "" here and the crate name there.
mod binary_name_read_policy {
    use std::collections::HashMap;
    use std::fs;
    use std::path::{Path, PathBuf};

    use anodizer_core::artifact::{Artifact, ArtifactKind};

    #[test]
    fn completions_binary_name_falls_back_to_the_file_name() {
        // Completions/man generation named a metadata-less binary after the
        // CRATE, so its generated files disagreed with the archive entries
        // for the very same binary. With no host binary at all there is no
        // artifact to read, and the crate name is all that is left.
        let bin = Artifact {
            kind: ArtifactKind::Binary,
            name: String::new(),
            path: PathBuf::from("/tmp/x86_64-unknown-linux-gnu/myhelper"),
            target: Some("x86_64-unknown-linux-gnu".to_string()),
            crate_name: "myapp".to_string(),
            metadata: HashMap::new(),
            size: None,
        };
        assert_eq!(
            crate::completions_gen::binary_name(Some(&bin), "myapp"),
            "myhelper"
        );
        assert_eq!(crate::completions_gen::binary_name(None, "myapp"), "myapp");
    }

    #[test]
    fn metadata_binary_is_never_read_raw_in_this_stage() {
        // The workspace-wide guard is `.claude/scripts/audit-binary-name.sh`;
        // this test keeps the stage's own population at zero even when the
        // audit is not on the path a contributor ran.
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut hits: Vec<(String, usize)> = Vec::new();
        for path in anodizer_core::test_helpers::test_sources::rust_sources(&src) {
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            let body = fs::read_to_string(&path).unwrap();
            for (i, line) in body.lines().enumerate() {
                // Matched on the call shape alone: rustfmt splits the
                // receiver onto its own line, so `metadata.get("binary")`
                // never appears in one line of source.
                if line.contains(".get(\"binary\")")
                    || line.contains("[\"binary\"]")
                    || line.contains("contains_key(\"binary\")")
                    || line.contains("remove(\"binary\")")
                {
                    hits.push((name.clone(), i + 1));
                }
            }
        }
        assert!(
            hits.is_empty(),
            "every binary name must come from `Artifact::binary_name`; found {hits:?}"
        );
    }
}

// Archive close: every writer flushes through `finish_archive_file`

/// Decode one archive of `format` at `path` and return its entry names with
/// their bytes. A truncated archive — the shape a dropped, unsynced `File`
/// leaves behind — fails to decode here rather than passing as a success.
fn round_trip_archive(format: &str, path: &Path) -> HashMap<String, Vec<u8>> {
    let bytes =
        fs::read(path).unwrap_or_else(|e| panic!("[{format}] read {}: {e}", path.display()));
    assert!(!bytes.is_empty(), "[{format}] archive is empty");
    match format {
        "zip" => {
            let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes))
                .unwrap_or_else(|e| panic!("[{format}] open zip: {e}"));
            let mut out = HashMap::new();
            for i in 0..zip.len() {
                let mut entry = zip.by_index(i).unwrap();
                let name = entry.name().unwrap().into_owned();
                let mut content = Vec::new();
                std::io::Read::read_to_end(&mut entry, &mut content).unwrap();
                out.insert(name, content);
            }
            out
        }
        "tar" => read_tar_entries(tar::Archive::new(std::io::Cursor::new(bytes))),
        "tar.gz" | "tgz" => read_tar_entries(tar::Archive::new(flate2::read::GzDecoder::new(
            std::io::Cursor::new(bytes),
        ))),
        "tar.xz" | "txz" => read_tar_entries(tar::Archive::new(xz2::read::XzDecoder::new(
            std::io::Cursor::new(bytes),
        ))),
        "tar.zst" | "tzst" => read_tar_entries(tar::Archive::new(
            zstd::Decoder::new(std::io::Cursor::new(bytes)).unwrap(),
        )),
        "gz" => {
            let mut content = Vec::new();
            std::io::Read::read_to_end(
                &mut flate2::read::GzDecoder::new(std::io::Cursor::new(bytes)),
                &mut content,
            )
            .unwrap_or_else(|e| panic!("[{format}] decode: {e}"));
            // A single-file codec stores no entry table, so the name the
            // archive stands for is the one the writer stripped the suffix
            // from — assert on that rather than on a synthetic key.
            let name = path
                .file_stem()
                .unwrap_or_else(|| panic!("[{format}] output has no stem"))
                .to_string_lossy()
                .into_owned();
            HashMap::from([(name, content)])
        }
        "xz" => {
            let mut content = Vec::new();
            std::io::Read::read_to_end(
                &mut xz2::read::XzDecoder::new(std::io::Cursor::new(bytes)),
                &mut content,
            )
            .unwrap_or_else(|e| panic!("[{format}] decode: {e}"));
            // A single-file codec stores no entry table, so the name the
            // archive stands for is the one the writer stripped the suffix
            // from — assert on that rather than on a synthetic key.
            let name = path
                .file_stem()
                .unwrap_or_else(|| panic!("[{format}] output has no stem"))
                .to_string_lossy()
                .into_owned();
            HashMap::from([(name, content)])
        }
        other => panic!("no round-trip decoder for {other}"),
    }
}

#[test]
fn every_format_syncs_its_archive_file() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("myapp");
    fs::write(&src, b"binary content").unwrap();

    for format in ["tar", "tar.gz", "tar.xz", "tar.zst", "zip", "gz", "xz"] {
        let out = tmp.path().join(format!("myapp.{format}"));
        match format {
            "tar" => create_tar(&[&src], &out, None, None, None, None),
            "tar.gz" => create_tar_gz(&[&src], &out, None, None, None, None),
            "tar.xz" => create_tar_xz(&[&src], &out, None, None, None, None),
            "tar.zst" => create_tar_zst(&[&src], &out, None, None, None, None),
            "zip" => create_zip(&[&src], &out, None, None),
            "gz" => create_gz(&src, &out),
            "xz" => create_xz(&src, &out),
            other => panic!("unhandled format {other}"),
        }
        .unwrap_or_else(|e| panic!("[{format}] writer failed: {e:#}"));

        let entries = round_trip_archive(format, &out);
        assert!(
            entries.values().any(|v| v == b"binary content"),
            "[{format}] archive does not round-trip its payload; got {:?}",
            entries.keys().collect::<Vec<_>>()
        );
        assert!(
            entries.keys().any(|k| k.ends_with("myapp")),
            "[{format}] archive does not name the file it packed; got {:?}",
            entries.keys().collect::<Vec<_>>()
        );
    }
}

#[test]
fn write_archive_in_format_syncs_every_arm() {
    use anodizer_core::log::{StageLogger, Verbosity};

    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("myapp");
    fs::write(&src, b"binary content").unwrap();
    let entry = ArchiveEntry {
        src: src.clone(),
        archive_name: PathBuf::from("myapp"),
        info: None,
    };
    let log = StageLogger::new("archive", Verbosity::Normal);

    for format in [
        "zip", "tar.gz", "tgz", "tar.xz", "txz", "tar.zst", "tzst", "tar", "gz", "xz",
    ] {
        let out = tmp.path().join(format!("myapp-arm.{format}"));
        crate::run_helpers::write_archive_in_format(
            format,
            &out,
            &[&entry],
            &[src.as_path()],
            None,
            false,
            &log,
        )
        .unwrap_or_else(|e| panic!("[{format}] arm failed: {e:#}"));

        let entries = round_trip_archive(format, &out);
        assert!(
            entries.values().any(|v| v == b"binary content"),
            "[{format}] arm does not round-trip its payload; got {:?}",
            entries.keys().collect::<Vec<_>>()
        );
    }
}

#[test]
#[cfg(unix)]
fn finish_archive_file_returns_a_write_back_error() {
    // A socket is a descriptor no unix can synchronize, so `fsync` fails on
    // every platform the CI matrix builds — unlike `fsync` on a character
    // device, which is EINVAL on Linux and a silent success on macOS.
    let (sock, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let file = File::from(std::os::fd::OwnedFd::from(sock));
    let path = Path::new("dist/app.zip");
    let err = formats::finish_archive_file(file, "zip", path)
        .expect_err("a failing sync_all must reach the caller");
    assert_eq!(
        err.to_string(),
        "zip: failed to close archive file dist/app.zip"
    );
}

/// The `binary` archive format publishes a file the run goes on to checksum,
/// sign and upload, so its destination owes the same close-time write-back
/// check every other writer performs.
#[test]
fn copy_binary_finishes_through_the_helper() {
    let body =
        anodizer_core::test_helpers::test_sources::function_bodies(include_str!("formats.rs"))
            .into_iter()
            .find(|b| b.contains("pub fn copy_binary("))
            .expect("copy_binary must exist in formats.rs");
    assert!(
        body.contains("finish_archive_file("),
        "copy_binary must close its destination through the helper; got: {body}"
    );
    assert!(
        !body.contains("fs::copy("),
        "fs::copy drops the destination without reporting its close error; got: {body}"
    );
}

/// The copied binary keeps the source's mode: `fs::copy` carried it across for
/// free and an explicit create does not.
#[test]
#[cfg(unix)]
fn copy_binary_keeps_the_executable_bit() {
    use std::os::unix::fs::PermissionsExt as _;

    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("myapp");
    fs::write(&src, b"binary bytes").unwrap();
    // exec-writer-ok: the fixture is copied and stat'd, never executed
    fs::set_permissions(&src, fs::Permissions::from_mode(0o755)).unwrap();
    let dest = tmp.path().join("myapp-copy");
    copy_binary(&src, &dest).unwrap();
    assert_eq!(
        fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
        0o755,
        "the copied binary must stay executable"
    );
}

/// Every writer that opens an output file closes it through
/// `finish_archive_file`, checked as a RATIO of two counts, with no hand-written total:
/// a writer added with its own `File::create` and no helper call moves one side
/// of the equality and fails here. The tar and zip containers open and close in
/// `write_tar_archive` / `write_zip_archive`, so each format contributes one
/// pair no matter how many entry writers feed it.
#[test]
fn every_archive_writer_matches_a_finish_call() {
    let mut opens = 0usize;
    let mut finishes = 0usize;
    for src in [include_str!("formats.rs"), include_str!("run_helpers.rs")] {
        for line in src.lines() {
            let line = line.trim_start();
            if line.starts_with("//") || line.starts_with("pub(crate) fn finish_archive_file(") {
                continue;
            }
            opens += line.matches("File::create(").count();
            finishes += line.matches("finish_archive_file(").count();
        }
    }
    assert_eq!(
        opens, finishes,
        "every File::create in the archive writers must be paired with a \
         finish_archive_file call ({opens} opened, {finishes} finished)"
    );
    assert!(
        opens >= 5,
        "the writer population shrank to {opens}; a removed writer needs a \
         deliberate decision and an update to this test"
    );
    assert_eq!(
        include_str!("formats.rs").matches("sync_all()").count(),
        1,
        "sync_all belongs to finish_archive_file alone"
    );
    assert_eq!(
        include_str!("run_helpers.rs").matches("sync_all()").count(),
        0,
        "sync_all belongs to finish_archive_file alone"
    );
}

/// Two builds of one triple at different micro-architecture levels are
/// different machine code, so each must get its own archive. Keying the group
/// on the triple alone merged them and named the single archive after
/// whichever binary the registry held first, so one of the two builds never
/// shipped.
#[test]
fn two_amd64_variants_of_one_triple_produce_two_archives() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, CrateConfig};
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
            archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                formats: Some(vec!["tar.gz".to_string()]),
                ..Default::default()
            }]),
            ..Default::default()
        }])
        .build();

    for (dir, variant) in [("v1", None), ("v3", Some("v3"))] {
        let bin_dir = tmp.path().join(dir);
        fs::create_dir_all(&bin_dir).unwrap();
        let bin_path = bin_dir.join("myapp");
        fs::write(&bin_path, dir.as_bytes()).unwrap();

        let mut meta = HashMap::new();
        meta.insert("binary".to_string(), "myapp".to_string());
        if let Some(v) = variant {
            meta.insert("amd64_variant".to_string(), v.to_string());
        }

        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Binary,
            name: String::new(),
            path: bin_path,
            target: Some("x86_64-unknown-linux-gnu".to_string()),
            crate_name: "myapp".to_string(),
            metadata: meta,
            size: None,
        });
    }

    ArchiveStage.run(&mut ctx).unwrap();

    let mut names: Vec<String> = ctx
        .artifacts
        .by_kind(ArtifactKind::Archive)
        .iter()
        .map(|a| a.name.clone())
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "myapp_1.0.0_linux_amd64.tar.gz".to_string(),
            "myapp_1.0.0_linux_amd64v3.tar.gz".to_string()
        ]
    );
}

#[test]
fn an_archive_whose_if_is_falsy_is_reported_for_its_crate_once() {
    use anodizer_core::config::{ArchiveConfig, ArchivesConfig, CrateConfig};
    use anodizer_core::test_helpers::TestContextBuilder;

    let tmp = TempDir::new().unwrap();
    let bin_path = tmp.path().join("myapp");
    fs::write(&bin_path, b"fake binary").unwrap();
    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(tmp.path().join("dist"))
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            archives: ArchivesConfig::Configs(vec![
                ArchiveConfig {
                    formats: Some(vec!["tar.gz".to_string()]),
                    ..Default::default()
                },
                ArchiveConfig {
                    id: Some("zipped".to_string()),
                    formats: Some(vec!["zip".to_string()]),
                    if_condition: Some("{{ eq .Version \"9.9.9\" }}".to_string()),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        }])
        .build();
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: bin_path,
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "myapp".to_string(),
        metadata: HashMap::from([("binary".to_string(), "myapp".to_string())]),
        size: None,
    });
    let cap = anodizer_core::log::LogCapture::new();
    ctx.with_log_capture(cap.clone());
    ArchiveStage.run(&mut ctx).unwrap();
    anodizer_core::test_helpers::crate_gate::assert_crate_gate_reported(
        &ctx,
        &cap,
        "archive",
        "skipped archives[1] for crate 'myapp' — `if` condition evaluated falsy",
        "archives[1] for crate 'myapp'",
    );
    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    assert_eq!(archives.len(), 1);
    assert!(archives[0].path.to_string_lossy().ends_with(".tar.gz"));
}

/// A zip records the system that wrote it, and an unzipper reads an entry's
/// unix mode only from a unix-made entry. The zip crate defaults to the host,
/// so a zip written on Windows dropped the executable bit and differed byte
/// for byte from the same zip written on Linux.
#[test]
fn a_zip_entry_keeps_its_unix_mode_whatever_host_writes_it() {
    use anodizer_core::config::ArchiveFileInfo;

    let tmp = TempDir::new().unwrap();
    let bin_path = tmp.path().join("mybin");
    fs::write(&bin_path, b"binary content").unwrap();
    let archive_path = tmp.path().join("test.zip");
    let info = ArchiveFileInfo {
        mode: Some(anodizer_core::config::StringOrU32(0o755)),
        owner: None,
        group: None,
        mtime: None,
    };
    create_zip(&[&bin_path], &archive_path, None, Some(&info)).unwrap();

    let mut zip = zip::ZipArchive::new(File::open(&archive_path).unwrap()).unwrap();
    let entry = zip.by_index(0).unwrap();
    assert_eq!(entry.system(), zip::System::Unix);
    assert_eq!(entry.unix_mode().map(|m| m & 0o777), Some(0o755));
}

/// The zip options built or zip entries started in one function body
/// that do not name unix as their system: each `…FileOptions…::default()`
/// whose statement leaves out `.system(…System::Unix)`, plus one for a body
/// that starts an entry (`start_file`, `add_directory`, `add_symlink`, their
/// `_from_path` forms) or names a `FileOptions` type without naming unix at
/// all. Read with comments left out and whitespace squeezed; the second
/// count is the options and entry calls read.
fn zip_writes_without_unix(body: &str) -> (usize, usize) {
    use anodizer_core::test_helpers::test_sources::{cached_regex, without_comments};
    let squeezed: String = without_comments(body).split_whitespace().collect();
    let unix = cached_regex(r"\.system\((zip::)?(write::)?System::Unix\)");
    let built = cached_regex(r"\w*FileOptions(::<[^>]*>)?::default\(\)");
    let mut missing = 0;
    let mut read = 0;
    for m in built.find_iter(&squeezed) {
        read += 1;
        let statement = squeezed[m.end()..].split(';').next().unwrap_or_default();
        if !unix.is_match(statement) {
            missing += 1;
        }
    }
    let entry = cached_regex(
        r"\.(start_file|add_directory|add_symlink)(_from_path)?\(|\bFileOptions\b|\w+FileOptions\b",
    );
    let entries = entry.find_iter(&squeezed).count();
    read += entries;
    if entries > 0 && !unix.is_match(&squeezed) {
        missing += 1;
    }
    (missing, read)
}

#[test]
fn the_zip_system_scan_reads_every_spelling_of_an_options_build_and_an_entry() {
    for body in [
        "fn f() { let o = SimpleFileOptions::default().unix_permissions(0o644); }",
        "fn f() { let o = zip::write::FullFileOptions::default(); }",
        "fn f() { let o = FileOptions::<()>::default(); }",
        "fn f() { let o = zip::write::SimpleFileOptions::default() // .system(zip::System::Unix)\n; }",
        "fn f(o: zip::write::SimpleFileOptions) { zip.start_file(n, o)?; }",
        "fn f(o: O) { zip.add_directory(n, o)?; }",
        "fn f(o: O) { zip.add_symlink(n, t, o)?; }",
        "fn f(o: O) { zip.start_file_from_path(p, o)?; }",
        "fn f() { let o: FileOptions<'_, ()> = Default::default(); }",
    ] {
        assert!(zip_writes_without_unix(body).0 > 0, "not read: {body}");
    }
    for body in [
        "fn f() { let o = SimpleFileOptions::default().system(zip::System::Unix); zip.start_file(n, o)?; }",
        "fn f() { let o = FullFileOptions::default()\n  .system(System::Unix)\n  .compression_method(m); zip.add_symlink(n, t, o)?; }",
        "fn f() { let a = 1; }",
    ] {
        assert_eq!(zip_writes_without_unix(body).0, 0, "misread: {body}");
    }
}

/// Every zip the workspace writes names unix as its system, so the bytes and
/// the entry modes do not depend on the host (the test above, through one
/// writer). Options built in any spelling, and a function body starting an
/// entry or naming an options type, are read.
#[test]
fn every_zip_writer_names_unix_as_its_system() {
    let mut read = 0;
    let mut missing = Vec::new();
    for source in anodizer_core::test_helpers::test_sources::production_corpus() {
        for body in &source.bodies {
            let (here, seen) = zip_writes_without_unix(body);
            read += seen;
            if here > 0 {
                missing.push(format!(
                    "{}: {}",
                    anodizer_core::path_util::display_path(&source.path),
                    body.lines().next().unwrap_or_default().trim()
                ));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "a zip writer without .system(zip::System::Unix): {missing:#?}"
    );
    assert!(
        read >= 24,
        "the scan reads every zip options build and entry, found {read}"
    );
}
