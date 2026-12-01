//! Tests for the NPM publisher (restored + realigned to optional-deps).

// path-stubs: npm — the EnvGuard swaps below put a hand-built `npm` on PATH

use anodizer_core::artifact::{Artifact, ArtifactKind};
use anodizer_core::config::{
    BuildConfig, Config, CrateConfig, MetadataConfig, NpmAuthMode, NpmConfig, NpmMode,
    StringOrBool, UniversalBinaryConfig,
};
use anodizer_core::test_helpers::TestContextBuilder;
use anodizer_core::{PreflightCheck, Publisher, PublisherGroup};
// Used only by unix-gated tests here; the gates must match or the imports
// read as unused on a Windows build.
#[cfg(unix)]
use anodizer_core::PublisherOutcome;
#[cfg(unix)]
use anodizer_core::test_helpers::env::EnvGuard;

use super::manifest::{
    PlatformBinary, collect_platform_binaries, effective_provenance_override, npm_triple,
    render_package_json, render_postinstall_js, resolve_access, resolve_extra_files,
    resolve_format, resolve_name, resolve_registry, resolve_tag, runner_supports_npm_provenance,
};
use super::optional_deps::{MetapackageFiles, OptionalDepsLayout, generate_layout};
use super::publish::{
    AuthDecision, NpmAuth, NpmPublishOutcome, PackageExistence, assemble_optional_deps_tarball,
    assemble_postinstall_tarball, build_npm_publish_command, decide_auth,
    dist_tag_guarded_against_regression, encode_package_path, guard_latest_regression,
    is_npm_config_credential_var, is_transient_npm_publish_stderr, probe_dist_tag_latest,
    probe_package_existence, publish_to_npm, publish_with_oidc_fallback, resolve_auth_for_package,
    retry_npm_publish, write_npmrc,
};
use super::publisher::NpmPublisher;
use anodizer_core::test_helpers::responder::{canned_http_response, spawn_oneshot_http_responder};
use std::sync::atomic::Ordering;

/// The layout's metapackage files, asserted present (the default — every test
/// that skips the metapackage checks `metapackage_files.is_none()` directly).
fn meta_files(layout: &OptionalDepsLayout) -> &MetapackageFiles {
    layout
        .metapackage_files
        .as_ref()
        .expect("metapackage files present")
}

fn demo_crate() -> CrateConfig {
    CrateConfig {
        name: "demo".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        ..Default::default()
    }
}

fn npm_cfg() -> NpmConfig {
    NpmConfig {
        mode: NpmMode::Postinstall,
        name: Some("anodizer-demo".into()),
        ..Default::default()
    }
}

fn scoped_cfg() -> NpmConfig {
    NpmConfig {
        mode: NpmMode::Postinstall,
        name: Some("@anodizer/demo".into()),
        access: Some("public".into()),
        ..Default::default()
    }
}

fn add_archive(
    ctx: &mut anodizer_core::context::Context,
    target: &str,
    sha: impl Into<String>,
    url: &str,
) {
    let sha = sha.into();
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Archive,
        path: std::path::PathBuf::from(format!("/tmp/demo-{target}.tgz")),
        name: format!("demo-{target}.tgz"),
        target: Some(target.to_string()),
        crate_name: "demo".to_string(),
        metadata: {
            let mut m = std::collections::HashMap::new();
            m.insert("sha256".to_string(), sha.to_string());
            m.insert("url".to_string(), url.to_string());
            m
        },
        size: None,
    });
}

/// Add an `UploadableBinary` artifact backed by a real on-disk file (so the
/// publish path can read its bytes). Returns the binary basename.
fn add_binary(
    ctx: &mut anodizer_core::context::Context,
    dir: &std::path::Path,
    target: &str,
    basename: &str,
) {
    let path = dir.join(format!("{basename}-{target}"));
    std::fs::write(&path, format!("ELF-{target}").as_bytes()).expect("write fake binary");
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::UploadableBinary,
        path,
        name: basename.to_string(),
        target: Some(target.to_string()),
        crate_name: "demo".to_string(),
        metadata: std::collections::HashMap::new(),
        size: None,
    });
}

// Config parsing

#[test]
fn parse_minimal_npms_block_defaults_to_optional_deps() {
    let yaml = r#"
project_name: demo
crates:
  - name: demo
    path: .
    tag_template: "v{{ .Version }}"
npms:
  - scope: "@anodizer"
    metapackage: demo
"#;
    let cfg: Config = serde_yaml_ng::from_str(yaml).expect("parse minimal npms");
    let entries = cfg.npms.expect("npms set");
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0].mode,
        NpmMode::OptionalDeps,
        "default is optional-deps"
    );
    assert!(entries[0].libc_aware, "libc_aware defaults true");
    assert_eq!(entries[0].scope.as_deref(), Some("@anodizer"));
}

#[test]
fn parse_full_npms_block() {
    let yaml = r#"
project_name: demo
crates:
  - name: demo
    path: .
    tag_template: "v{{ .Version }}"
npms:
  - id: primary
    mode: postinstall
    name: "@anodizer/demo"
    description: "A demo"
    homepage: "https://example.com"
    license: MIT
    author: "Anodizer"
    repository: "https://github.com/anodizer/demo"
    bugs: "https://github.com/anodizer/demo/issues"
    keywords: [cli, demo]
    access: public
    tag: next
    format: tgz
    libc_aware: false
    registry: "https://npm.pkg.github.com"
    ids: [demo]
    skip: false
    required: true
    if: "{{ ne .Prerelease \"\" }}"
    engines:
      node: ">=14"
    files: [shim.js, README.md]
    provenance: false
"#;
    let cfg: Config = serde_yaml_ng::from_str(yaml).expect("parse full npms");
    let entry = &cfg.npms.as_ref().unwrap()[0];
    assert_eq!(entry.id.as_deref(), Some("primary"));
    assert_eq!(entry.mode, NpmMode::Postinstall);
    assert!(!entry.libc_aware);
    assert_eq!(entry.access.as_deref(), Some("public"));
    assert_eq!(entry.tag.as_deref(), Some("next"));
    assert!(matches!(entry.required, Some(true)));
    assert!(entry.if_condition.is_some());
    // First-class engines / files / provenance round-trip (deny_unknown_fields).
    assert_eq!(
        entry
            .engines
            .as_ref()
            .and_then(|e| e.get("node"))
            .map(String::as_str),
        Some(">=14")
    );
    assert_eq!(
        entry.files.as_deref(),
        Some(&["shim.js".to_string(), "README.md".to_string()][..])
    );
    assert_eq!(entry.provenance, Some(false));
}

#[test]
fn npm_config_defaults_resolve_correctly() {
    let cfg = NpmConfig::default();
    assert_eq!(cfg.mode, NpmMode::OptionalDeps);
    assert!(cfg.libc_aware);
    let ctx = anodizer_core::test_helpers::TestContextBuilder::new().build();
    assert_eq!(resolve_tag(&ctx, &cfg).unwrap(), "latest");
    assert_eq!(resolve_format(&cfg), "tgz");
    assert_eq!(
        resolve_registry(&ctx, &cfg).unwrap().as_str(),
        "https://registry.npmjs.org"
    );
    assert!(resolve_access(&cfg).is_none());
    assert_eq!(
        resolve_extra_files(&cfg),
        vec!["README*".to_string(), "LICENSE*".to_string()]
    );
}

#[test]
fn resolve_name_falls_back_to_crate_name() {
    let cfg = NpmConfig::default();
    assert_eq!(resolve_name(&cfg, "demo"), "demo");
}

#[test]
fn resolve_name_uses_configured_name_when_set() {
    let cfg = NpmConfig {
        name: Some("@scope/foo".into()),
        ..Default::default()
    };
    assert_eq!(resolve_name(&cfg, "demo"), "@scope/foo");
}

// target -> npm triple derivation (rule #11 — derived from real targets)

#[test]
fn npm_triple_derives_os_cpu_libc_from_target() {
    let t = npm_triple("x86_64-unknown-linux-musl").expect("linux musl");
    assert_eq!(t.os, "linux");
    assert_eq!(t.cpu, "x64");
    assert_eq!(t.libc, "musl");

    let t = npm_triple("x86_64-unknown-linux-gnu").expect("linux gnu");
    assert_eq!(t.os, "linux");
    assert_eq!(t.cpu, "x64");
    assert_eq!(t.libc, "glibc", "gnu maps to npm's glibc");

    let t = npm_triple("aarch64-apple-darwin").expect("darwin arm64");
    assert_eq!(t.os, "darwin");
    assert_eq!(t.cpu, "arm64");
    assert_eq!(t.libc, "", "darwin has no libc selector");

    let t = npm_triple("x86_64-pc-windows-msvc").expect("win x64");
    assert_eq!(t.os, "win32");
    assert_eq!(t.cpu, "x64");
    assert_eq!(t.libc, "");

    let t = npm_triple("i686-pc-windows-msvc").expect("win ia32");
    assert_eq!(t.cpu, "ia32");
}

#[test]
fn npm_triple_rejects_unsupported() {
    assert!(npm_triple("sparc64-unknown-linux-gnu").is_none());
    assert!(npm_triple("x86_64-unknown-haiku").is_none());
}

/// Apple-but-not-macOS targets must not become a `darwin` npm package: a
/// watchOS/tvOS archive (os="darwin" via map_target) or an iOS archive would
/// otherwise be pulled by `npm install` on a real macOS host and fail.
#[test]
fn npm_triple_rejects_apple_non_macos() {
    assert!(
        npm_triple("aarch64-apple-darwin").is_some(),
        "genuine macOS stays supported"
    );
    for triple in [
        "aarch64-apple-ios",
        "aarch64-apple-watchos",
        "aarch64-apple-tvos",
    ] {
        assert!(
            npm_triple(triple).is_none(),
            "{triple} must not map to an npm package"
        );
    }
}

// Platform-binary collection (postinstall mode)

#[test]
fn collect_platform_binaries_maps_archive_artifacts() {
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .crates(vec![demo_crate()])
        .build();
    add_archive(
        &mut ctx,
        "x86_64-unknown-linux-gnu",
        "11".repeat(32),
        "https://example.com/demo-linux-x64.tgz",
    );
    add_archive(
        &mut ctx,
        "aarch64-apple-darwin",
        "22".repeat(32),
        "https://example.com/demo-darwin-arm64.tgz",
    );

    let cfg = npm_cfg();
    let bins = collect_platform_binaries(&ctx, &cfg, "demo", "1.2.3", &ctx.logger("publish"))
        .expect("collect");
    assert_eq!(bins.len(), 2);
    assert_eq!(bins[0].os, "darwin");
    assert_eq!(bins[0].cpu, "arm64");
    assert_eq!(bins[1].os, "linux");
    assert_eq!(bins[1].cpu, "x64");
    assert_eq!(bins[1].url, "https://example.com/demo-linux-x64.tgz");
}

// package.json generation (postinstall mode)

fn one_binary(os: &str, cpu: &str) -> PlatformBinary {
    PlatformBinary {
        os: os.to_string(),
        cpu: cpu.to_string(),
        url: format!("https://example.com/demo-{os}-{cpu}.tgz"),
        sha256: "a".repeat(64),
        format: "tgz".to_string(),
    }
}

#[test]
fn render_package_json_emits_canonical_fields() {
    let ctx = TestContextBuilder::new().project_name("demo").build();
    let cfg = npm_cfg();
    let bins = vec![one_binary("linux", "x64")];
    let body = render_package_json(&ctx, &cfg, "anodizer-demo", "demo", "1.2.3", &bins, None)
        .expect("render");
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("valid json");
    assert_eq!(parsed["name"], "anodizer-demo");
    assert_eq!(parsed["version"], "1.2.3");
    assert_eq!(parsed["scripts"]["postinstall"], "node ./postinstall.js");
    assert_eq!(parsed["anodizer"]["binaries"][0]["os"], "linux");
    assert_eq!(parsed["bin"]["anodizer-demo"], "bin/anodizer-demo.js");
}

#[test]
fn render_package_json_metadata_fallback() {
    let cfg_top = Config {
        project_name: "demo".to_string(),
        metadata: Some(MetadataConfig {
            description: Some("From metadata".to_string()),
            homepage: Some("https://meta.example.com".to_string()),
            license: Some("Apache-2.0".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let ctx = anodizer_core::context::Context::new(
        cfg_top,
        anodizer_core::context::ContextOptions::default(),
    );
    let cfg = NpmConfig {
        mode: NpmMode::Postinstall,
        name: Some("demo".into()),
        ..Default::default()
    };
    let body = render_package_json(&ctx, &cfg, "demo", "demo", "1.0.0", &[], None).expect("render");
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("valid json");
    assert_eq!(parsed["description"], "From metadata");
    assert_eq!(parsed["homepage"], "https://meta.example.com");
    assert_eq!(parsed["license"], "Apache-2.0");
}

#[test]
fn compound_spdx_license_emitted_verbatim() {
    // npm passes the SPDX license through unchanged: a dual `MIT OR Apache-2.0`
    // expression derived from project metadata must end up in package.json's
    // `license` field as the exact string, unsplit and unreshaped.
    let cfg_top = Config {
        project_name: "demo".to_string(),
        metadata: Some(MetadataConfig {
            license: Some("MIT OR Apache-2.0".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let ctx = anodizer_core::context::Context::new(
        cfg_top,
        anodizer_core::context::ContextOptions::default(),
    );
    let cfg = NpmConfig {
        mode: NpmMode::Postinstall,
        name: Some("demo".into()),
        ..Default::default()
    };
    let body = render_package_json(&ctx, &cfg, "demo", "demo", "1.0.0", &[], None).expect("render");
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("valid json");
    assert_eq!(parsed["license"], "MIT OR Apache-2.0");
}

#[test]
fn render_package_json_extra_can_override_root_keys() {
    let ctx = TestContextBuilder::new().project_name("demo").build();
    let mut extra = std::collections::HashMap::new();
    extra.insert(
        "description".to_string(),
        serde_json::Value::String("override".to_string()),
    );
    let cfg = NpmConfig {
        mode: NpmMode::Postinstall,
        name: Some("demo".into()),
        description: Some("original".into()),
        extra: Some(extra),
        ..Default::default()
    };
    let body = render_package_json(&ctx, &cfg, "demo", "demo", "1.0.0", &[], None).expect("render");
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("valid json");
    assert_eq!(parsed["description"], "override");
}

#[test]
fn render_postinstall_js_includes_platform_check_and_sha256() {
    let body = render_postinstall_js(&["demo".to_string()]);
    assert!(body.contains("process.platform"));
    assert!(body.contains("process.arch"));
    assert!(body.contains("sha256"));
    assert!(
        body.contains("\"demo\""),
        "TARGETS lists the binary basename"
    );
    // Every format branch is present, including uncompressed `tar` (-xf, no -z)
    // distinct from gzip'd `tgz`/`tar.gz` (-xzf), zip, and raw binary.
    assert!(body.contains("'binary'"));
    assert!(body.contains("unzip -o"));
    assert!(body.contains("=== 'tar'"));
    assert!(body.contains("tar -xf "));
    assert!(body.contains("tar -xzf "));
}

// Tarball assembly (postinstall mode)

fn ctx_with_archives() -> anodizer_core::context::Context {
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![demo_crate()])
        .build();
    add_archive(
        &mut ctx,
        "x86_64-unknown-linux-gnu",
        "11".repeat(32),
        "https://example.com/demo-linux-x64.tgz",
    );
    add_archive(
        &mut ctx,
        "aarch64-apple-darwin",
        "22".repeat(32),
        "https://example.com/demo-darwin-arm64.tgz",
    );
    ctx
}

#[test]
fn assemble_postinstall_tarball_is_reproducible() {
    let ctx = ctx_with_archives();
    let cfg = npm_cfg();
    let bins =
        collect_platform_binaries(&ctx, &cfg, "anodizer-demo", "1.2.3", &ctx.logger("publish"))
            .expect("collect");
    let log = ctx.logger("publish");
    let t1 = assemble_postinstall_tarball(&ctx, &log, &cfg, "demo", "1.2.3", &bins, None)
        .expect("assemble 1");
    let t2 = assemble_postinstall_tarball(&ctx, &log, &cfg, "demo", "1.2.3", &bins, None)
        .expect("assemble 2");
    let b1 = std::fs::read(&t1.tarball_path).expect("read 1");
    let b2 = std::fs::read(&t2.tarball_path).expect("read 2");
    assert_eq!(
        b1, b2,
        "two consecutive assemblies produced byte-different tarballs"
    );
}

#[test]
fn assemble_postinstall_tarball_scoped_package_basename() {
    let ctx = ctx_with_archives();
    let cfg = scoped_cfg();
    let bins = vec![one_binary("linux", "x64")];
    let log = ctx.logger("publish");
    let staged = assemble_postinstall_tarball(&ctx, &log, &cfg, "demo", "1.2.3", &bins, None)
        .expect("assemble");
    let fname = staged
        .tarball_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    assert_eq!(fname, "anodizer-demo-1.2.3.tgz");
}

/// A `description` template that fails to render (undefined field) falls
/// back to its raw `{{ }}` text and ends up in `package.json` —
/// `guard_no_unrendered` must hard-fail a real-publish assembly before
/// `write_deterministic` ever touches the staging dir.
#[test]
fn assemble_postinstall_tarball_residual_description_template_errors() {
    let ctx = ctx_with_archives();
    let mut cfg = npm_cfg();
    cfg.description = Some("{{ .NoSuchField }}".to_string());
    let bins = vec![one_binary("linux", "x64")];
    let log = ctx.logger("publish");
    match assemble_postinstall_tarball(&ctx, &log, &cfg, "demo", "1.2.3", &bins, None) {
        Ok(_) => panic!("a residual template delimiter in package.json must hard-fail"),
        Err(err) => assert!(
            format!("{err:#}").contains("npm package.json"),
            "error must name the manifest label; got: {err:#}"
        ),
    }
}

/// The same residual `description` template stays lenient on a dry-run
/// `Context`: `assemble_postinstall_tarball` runs unconditionally (staging
/// happens before `publish_postinstall`'s own dry-run gate), so the guard's
/// OWN dry-run leniency is what must carry this.
#[test]
fn assemble_postinstall_tarball_residual_description_template_dry_run_stays_lenient() {
    let mut ctx = ctx_with_archives();
    ctx.options.dry_run = true;
    let mut cfg = npm_cfg();
    cfg.description = Some("{{ .NoSuchField }}".to_string());
    let bins = vec![one_binary("linux", "x64")];
    let log = ctx.logger("publish");
    assemble_postinstall_tarball(&ctx, &log, &cfg, "demo", "1.2.3", &bins, None)
        .expect("dry-run context must stay lenient on a residual template");
}

// optional-deps layout generation (Part B — the realign)

fn optional_deps_ctx() -> (tempfile::TempDir, anodizer_core::context::Context) {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let mut ctx = TestContextBuilder::new()
        .sealed_env()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![demo_crate()])
        .build();
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-musl", "demo");
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-gnu", "demo");
    add_binary(&mut ctx, tmp.path(), "x86_64-apple-darwin", "demo");
    add_binary(&mut ctx, tmp.path(), "x86_64-pc-windows-msvc", "demo.exe");
    (tmp, ctx)
}

fn opt_cfg() -> NpmConfig {
    NpmConfig {
        scope: Some("@anodizer".into()),
        metapackage: Some("demo".into()),
        bin: Some("demo".into()),
        ..Default::default()
    }
}

#[test]
fn optional_deps_emits_per_platform_packages_with_derived_triples() {
    let (_tmp, ctx) = optional_deps_ctx();
    let layout = generate_layout(
        &ctx,
        &opt_cfg(),
        "demo",
        "1.2.3",
        None,
        &ctx.logger("publish"),
    )
    .expect("layout");

    // 4 distinct platform packages (musl + gnu are separate under libc_aware).
    let names: Vec<&str> = layout.platforms.iter().map(|p| p.name.as_str()).collect();
    assert!(
        names.contains(&"@anodizer/demo-linux-x64-musl"),
        "{names:?}"
    );
    assert!(
        names.contains(&"@anodizer/demo-linux-x64-glibc"),
        "{names:?}"
    );
    assert!(names.contains(&"@anodizer/demo-darwin-x64"), "{names:?}");
    assert!(names.contains(&"@anodizer/demo-win32-x64"), "{names:?}");

    // linux-x64-musl package.json carries os/cpu/libc selectors.
    let musl = layout
        .platforms
        .iter()
        .find(|p| p.name == "@anodizer/demo-linux-x64-musl")
        .expect("musl pkg");
    let j: serde_json::Value = serde_json::from_str(&musl.package_json).expect("json");
    assert_eq!(j["os"], serde_json::json!(["linux"]));
    assert_eq!(j["cpu"], serde_json::json!(["x64"]));
    assert_eq!(j["libc"], serde_json::json!(["musl"]));

    // darwin package has NO libc selector.
    let darwin = layout
        .platforms
        .iter()
        .find(|p| p.name == "@anodizer/demo-darwin-x64")
        .expect("darwin pkg");
    let j: serde_json::Value = serde_json::from_str(&darwin.package_json).expect("json");
    assert_eq!(j["os"], serde_json::json!(["darwin"]));
    assert!(j.get("libc").is_none(), "darwin must not carry libc");

    // gnu -> glibc in the libc field.
    let gnu = layout
        .platforms
        .iter()
        .find(|p| p.name == "@anodizer/demo-linux-x64-glibc")
        .expect("glibc pkg");
    let j: serde_json::Value = serde_json::from_str(&gnu.package_json).expect("json");
    assert_eq!(j["libc"], serde_json::json!(["glibc"]));
}

#[test]
fn optional_deps_metapackage_lists_all_platform_deps_and_shim() {
    let (_tmp, ctx) = optional_deps_ctx();
    let layout = generate_layout(
        &ctx,
        &opt_cfg(),
        "demo",
        "1.2.3",
        None,
        &ctx.logger("publish"),
    )
    .expect("layout");

    let meta: serde_json::Value =
        serde_json::from_str(&meta_files(&layout).package_json).expect("json");
    assert_eq!(meta["name"], "demo");
    assert_eq!(meta["bin"]["demo"], "shim.js");
    let opt = meta["optionalDependencies"].as_object().expect("opt deps");
    assert_eq!(opt.len(), 4, "all four platform pkgs listed");
    for p in &layout.platforms {
        assert_eq!(opt[&p.name], "1.2.3", "{} listed at version", p.name);
    }

    // shim resolves via require.resolve and detects musl.
    let mf = meta_files(&layout);
    let shim = &mf.shims[0].contents;
    assert!(shim.contains("require.resolve"));
    assert!(shim.contains("BINARY_OVERRIDE"));
    assert!(shim.contains("musl"));
    assert!(shim.contains("@anodizer/demo-linux-x64-musl"));
}

#[test]
fn optional_deps_libc_aware_false_collapses_linux() {
    let (_tmp, ctx) = optional_deps_ctx();
    let cfg = NpmConfig {
        libc_aware: false,
        ..opt_cfg()
    };
    let layout =
        generate_layout(&ctx, &cfg, "demo", "1.2.3", None, &ctx.logger("publish")).expect("layout");
    let names: Vec<&str> = layout.platforms.iter().map(|p| p.name.as_str()).collect();
    // musl + gnu collapse to one linux-x64 package (no libc suffix).
    assert!(names.contains(&"@anodizer/demo-linux-x64"), "{names:?}");
    assert!(!names.iter().any(|n| n.contains("musl")), "{names:?}");
    assert!(!names.iter().any(|n| n.contains("glibc")), "{names:?}");
    // The collapsed linux package emits no libc selector.
    let linux = layout
        .platforms
        .iter()
        .find(|p| p.name == "@anodizer/demo-linux-x64")
        .expect("linux pkg");
    let j: serde_json::Value = serde_json::from_str(&linux.package_json).expect("json");
    assert!(j.get("libc").is_none());
}

#[test]
fn optional_deps_libc_aware_false_collapse_keeps_glibc_deterministically() {
    // Insertion order favors musl (added first), yet the not-libc-aware
    // collapse must deterministically retain the GLIBC binary — the winner is
    // defined by libc rank, whatever the artifact-insertion order. On the pre-fix code
    // (stable sort + dedup-keep-first) the musl binary would survive here.
    let tmp = tempfile::TempDir::new().expect("tmp");
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![demo_crate()])
        .build();
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-musl", "demo");
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-gnu", "demo");

    let cfg = NpmConfig {
        libc_aware: false,
        ..opt_cfg()
    };
    let layout =
        generate_layout(&ctx, &cfg, "demo", "1.2.3", None, &ctx.logger("publish")).expect("layout");

    let linux = layout
        .platforms
        .iter()
        .find(|p| p.name == "@anodizer/demo-linux-x64")
        .expect("collapsed linux pkg");
    let src = linux.binaries[0].src.to_string_lossy();
    assert!(
        src.ends_with("x86_64-unknown-linux-gnu"),
        "collapse must keep the glibc binary deterministically, got {src}"
    );
    assert_eq!(
        linux.triple.libc, "glibc",
        "retained triple must be glibc, got {:?}",
        linux.triple.libc
    );
}

/// With `libc_aware: false`, a configured gnu+musl pair collapses into ONE
/// `linux-x64` identity (the same identity a `platform_suffix` computation
/// gives both triples). When both are CONFIGURED but only the musl shard
/// actually built, the surviving musl artifact still maps to `linux-x64` and
/// must not satisfy the identity on its own: the glibc/musl dedup elsewhere
/// in this file always prefers glibc when both are present, so a config that
/// names a glibc target promises glibc content — silently serving musl in
/// its place is the same class of promise-breaking substitution a dropped
/// shard causes.
#[test]
fn optional_deps_libc_aware_false_dropped_gnu_shard_not_satisfied_by_surviving_musl() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let krate = CrateConfig {
        builds: Some(vec![BuildConfig {
            binary: Some("demo".to_string()),
            targets: Some(vec![
                "x86_64-unknown-linux-gnu".to_string(),
                "x86_64-unknown-linux-musl".to_string(),
            ]),
            ..Default::default()
        }]),
        ..demo_crate()
    };
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![krate])
        .build();
    // x86_64-unknown-linux-gnu is genuinely dropped; only the musl shard
    // survives.
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-musl", "demo");

    let cfg = NpmConfig {
        libc_aware: false,
        ..opt_cfg()
    };
    let err = generate_layout(&ctx, &cfg, "demo", "1.2.3", None, &ctx.logger("publish"))
        .expect_err(
            "a dropped glibc shard must not be silently satisfied by a surviving musl \
             artifact backing the same collapsed linux-x64 identity",
        );
    let msg = err.to_string();
    assert!(msg.contains("linux-x64"), "{msg}");
    assert!(msg.contains("x86_64-unknown-linux-gnu"), "{msg}");
}

/// Regression guard: when both the gnu and musl shards for a collapsed
/// identity actually build, the gate must pass — the dedup-winner check
/// added above must not turn a genuinely complete build into a false
/// failure.
#[test]
fn optional_deps_libc_aware_false_both_shards_present_satisfies_gate() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let krate = CrateConfig {
        builds: Some(vec![BuildConfig {
            binary: Some("demo".to_string()),
            targets: Some(vec![
                "x86_64-unknown-linux-gnu".to_string(),
                "x86_64-unknown-linux-musl".to_string(),
            ]),
            ..Default::default()
        }]),
        ..demo_crate()
    };
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![krate])
        .build();
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-gnu", "demo");
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-musl", "demo");

    let cfg = NpmConfig {
        libc_aware: false,
        ..opt_cfg()
    };
    let layout = generate_layout(&ctx, &cfg, "demo", "1.2.3", None, &ctx.logger("publish"))
        .expect("both shards present must satisfy the collapsed linux-x64 identity");
    let names: Vec<&str> = layout.platforms.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, vec!["@anodizer/demo-linux-x64"], "{names:?}");
}

/// Regression guard: when only musl is CONFIGURED (glibc was never a target
/// at all), the musl artifact alone must satisfy its own identity — the
/// dedup-winner check must only apply when a higher-ranked libc is actually
/// among the configured triples for that identity.
#[test]
fn optional_deps_libc_aware_false_musl_only_configured_satisfied_by_musl_artifact() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let krate = CrateConfig {
        builds: Some(vec![BuildConfig {
            binary: Some("demo".to_string()),
            targets: Some(vec!["x86_64-unknown-linux-musl".to_string()]),
            ..Default::default()
        }]),
        ..demo_crate()
    };
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![krate])
        .build();
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-musl", "demo");

    let cfg = NpmConfig {
        libc_aware: false,
        ..opt_cfg()
    };
    let layout = generate_layout(&ctx, &cfg, "demo", "1.2.3", None, &ctx.logger("publish"))
        .expect("a musl-only configured target must be satisfied by its own artifact");
    let names: Vec<&str> = layout.platforms.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, vec!["@anodizer/demo-linux-x64"], "{names:?}");
}

#[test]
fn optional_deps_bins_map_co_locates_all_command_binaries_per_platform() {
    // A multi-command `bins:` tool (e.g. hurl + hurlfmt) emits one binary
    // artifact per command for the SAME platform. Model A: each platform gets
    // ONE package embedding EVERY command binary; the metapackage emits one
    // launcher shim per command, each resolving its own binary.
    let tmp = tempfile::TempDir::new().expect("tmp");
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![demo_crate()])
        .build();
    // Two commands × two platforms = four artifacts.
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-gnu", "hurl");
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-gnu", "hurlfmt");
    add_binary(&mut ctx, tmp.path(), "x86_64-apple-darwin", "hurl");
    add_binary(&mut ctx, tmp.path(), "x86_64-apple-darwin", "hurlfmt");

    let mut bins = std::collections::BTreeMap::new();
    bins.insert("hurl".to_string(), "hurl".to_string());
    bins.insert("hurlfmt".to_string(), "hurlfmt".to_string());
    let cfg = NpmConfig {
        bins: Some(bins),
        ..opt_cfg()
    };

    let layout =
        generate_layout(&ctx, &cfg, "demo", "1.2.3", None, &ctx.logger("publish")).expect("layout");

    // Exactly two platform packages (one per triple), NOT one per command.
    assert_eq!(
        layout.platforms.len(),
        2,
        "one package per platform, got {:?}",
        layout.platforms.iter().map(|p| &p.name).collect::<Vec<_>>()
    );

    // The linux package embeds BOTH command binaries side by side.
    let linux = layout
        .platforms
        .iter()
        .find(|p| p.name == "@anodizer/demo-linux-x64-glibc")
        .expect("linux pkg");
    let mut subpaths: Vec<&str> = linux.binaries.iter().map(|b| b.subpath.as_str()).collect();
    subpaths.sort_unstable();
    assert_eq!(
        subpaths,
        vec!["hurl", "hurlfmt"],
        "linux package must embed both command binaries"
    );
    // Its `files` allowlist lists every embedded binary.
    let j: serde_json::Value = serde_json::from_str(&linux.package_json).expect("json");
    let files: Vec<&str> = j["files"]
        .as_array()
        .expect("files array")
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(files.contains(&"hurl"), "files must list hurl: {files:?}");
    assert!(
        files.contains(&"hurlfmt"),
        "files must list hurlfmt: {files:?}"
    );

    // The metapackage's bin map exposes both commands, each at its own shim.
    let meta: serde_json::Value =
        serde_json::from_str(&meta_files(&layout).package_json).expect("meta json");
    assert_eq!(meta["bin"]["hurl"], "hurl.js");
    assert_eq!(meta["bin"]["hurlfmt"], "hurlfmt.js");

    // Two launcher shims are rendered, each resolving its own binary.
    let mf = meta_files(&layout);
    let mut shim_files: Vec<&str> = mf.shims.iter().map(|s| s.filename.as_str()).collect();
    shim_files.sort_unstable();
    assert_eq!(shim_files, vec!["hurl.js", "hurlfmt.js"]);
    let hurlfmt_shim = mf
        .shims
        .iter()
        .find(|s| s.filename == "hurlfmt.js")
        .expect("hurlfmt shim");
    assert!(
        hurlfmt_shim.contents.contains("hurlfmt"),
        "hurlfmt shim must resolve the hurlfmt binary"
    );
}

#[test]
fn optional_deps_requires_scope() {
    let (_tmp, ctx) = optional_deps_ctx();
    let cfg = NpmConfig {
        scope: None,
        metapackage: Some("demo".into()),
        ..Default::default()
    };
    let err = generate_layout(&ctx, &cfg, "demo", "1.2.3", None, &ctx.logger("publish"))
        .expect_err("must require scope");
    assert!(err.to_string().contains("scope:"), "{err}");
}

#[test]
fn optional_deps_no_binaries_errors() {
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .crates(vec![demo_crate()])
        .build();
    let err = generate_layout(
        &ctx,
        &opt_cfg(),
        "demo",
        "1.2.3",
        None,
        &ctx.logger("publish"),
    )
    .expect_err("no binaries");
    assert!(err.to_string().contains("no binary artifacts"), "{err}");
}

#[test]
fn optional_deps_layout_is_deterministic() {
    let (_tmp, ctx) = optional_deps_ctx();
    let cfg = opt_cfg();
    let l1 =
        generate_layout(&ctx, &cfg, "demo", "1.2.3", None, &ctx.logger("publish")).expect("l1");
    let l2 =
        generate_layout(&ctx, &cfg, "demo", "1.2.3", None, &ctx.logger("publish")).expect("l2");
    assert_eq!(meta_files(&l1).package_json, meta_files(&l2).package_json);
    assert_eq!(
        meta_files(&l1).shims[0].contents,
        meta_files(&l2).shims[0].contents
    );
    let n1: Vec<&str> = l1.platforms.iter().map(|p| p.name.as_str()).collect();
    let n2: Vec<&str> = l2.platforms.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(n1, n2);
}

// Completeness gate — a configured target with no matching artifact must
// hard-error before any npm publish and never silently narrow optionalDependencies
// (npm versions are immutable; a partial platform set at version X can never
// be repaired at X).

/// The 8-target anodizer-shaped crate config: 6 targets on the first build
/// (gnu/darwin/msvc) + 2 musl targets on a second build — mirrors anodizer's
/// own `.anodizer.yaml`. `binary: Some(...)` bypasses the filesystem
/// `crate_declares_bin` probe so the expected target set is deterministic in
/// a unit test with no real Cargo.toml at `path: "."`.
fn demo_crate_with_targets(defaults_targets: &[&str], musl_targets: &[&str]) -> CrateConfig {
    CrateConfig {
        builds: Some(vec![
            BuildConfig {
                binary: Some("demo".to_string()),
                targets: Some(defaults_targets.iter().map(|s| s.to_string()).collect()),
                ..Default::default()
            },
            BuildConfig {
                binary: Some("demo".to_string()),
                targets: Some(musl_targets.iter().map(|s| s.to_string()).collect()),
                ..Default::default()
            },
        ]),
        ..demo_crate()
    }
}

const EIGHT_PLATFORM_DEFAULTS: &[&str] = &[
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
    "x86_64-pc-windows-msvc",
    "aarch64-pc-windows-msvc",
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
];
const EIGHT_PLATFORM_MUSL: &[&str] = &["x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl"];

#[test]
fn optional_deps_missing_expected_platform_errors_before_publish() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let krate = demo_crate_with_targets(EIGHT_PLATFORM_DEFAULTS, EIGHT_PLATFORM_MUSL);
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![krate])
        .build();
    // Present for 7 of 8 configured targets — drop x86_64-unknown-linux-gnu
    // (linux-x64-glibc), simulating a dist merge that dropped the shard.
    add_binary(&mut ctx, tmp.path(), "aarch64-apple-darwin", "demo");
    add_binary(&mut ctx, tmp.path(), "x86_64-apple-darwin", "demo");
    add_binary(&mut ctx, tmp.path(), "x86_64-pc-windows-msvc", "demo.exe");
    add_binary(&mut ctx, tmp.path(), "aarch64-pc-windows-msvc", "demo.exe");
    add_binary(&mut ctx, tmp.path(), "aarch64-unknown-linux-gnu", "demo");
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-musl", "demo");
    add_binary(&mut ctx, tmp.path(), "aarch64-unknown-linux-musl", "demo");

    let err = generate_layout(
        &ctx,
        &opt_cfg(),
        "demo",
        "1.2.3",
        None,
        &ctx.logger("publish"),
    )
    .expect_err("must error on missing platform, before any staging/publish");
    let msg = err.to_string();
    assert!(msg.contains("linux-x64-glibc"), "{msg}");
    assert!(msg.contains("under uploadable_binary."), "{msg}");
}

#[test]
fn optional_deps_targets_allowlist_narrows_expected_set_no_false_positive() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let krate = demo_crate_with_targets(EIGHT_PLATFORM_DEFAULTS, EIGHT_PLATFORM_MUSL);
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![krate])
        .build();
    // Only 2 of the 8 configured targets are present — but the entry's
    // `targets:` allowlist narrows expectations to exactly those 2, so the
    // other 6 (never in scope) must NOT be reported as missing.
    add_binary(&mut ctx, tmp.path(), "x86_64-apple-darwin", "demo");
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-gnu", "demo");

    let cfg = NpmConfig {
        targets: Some(vec![
            "x86_64-apple-darwin".to_string(),
            "x86_64-unknown-linux-gnu".to_string(),
        ]),
        ..opt_cfg()
    };
    let layout = generate_layout(&ctx, &cfg, "demo", "1.2.3", None, &ctx.logger("publish"))
        .expect("layout must succeed — allowlist narrows expected set to what's present");
    assert_eq!(layout.platforms.len(), 2, "{:?}", layout.platforms);
}

#[test]
fn optional_deps_all_expected_present_layout_unchanged() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let krate = demo_crate_with_targets(EIGHT_PLATFORM_DEFAULTS, EIGHT_PLATFORM_MUSL);
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![krate])
        .build();
    for t in EIGHT_PLATFORM_DEFAULTS.iter().chain(EIGHT_PLATFORM_MUSL) {
        let basename = if t.contains("windows") {
            "demo.exe"
        } else {
            "demo"
        };
        add_binary(&mut ctx, tmp.path(), t, basename);
    }
    let layout = generate_layout(
        &ctx,
        &opt_cfg(),
        "demo",
        "1.2.3",
        None,
        &ctx.logger("publish"),
    )
    .expect("layout");
    let names: Vec<&str> = layout.platforms.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names.len(), 8, "{names:?}");
}

/// `universal_binaries` with `replace: true` consumes the two
/// darwin per-arch artifacts (lipo'd into one `darwin-universal` artifact,
/// npm-unrecognized); the gate must not expect `darwin-x64`/`darwin-arm64`
/// artifacts that this crate can never produce once replaced.
#[test]
fn optional_deps_universal_replace_true_excludes_darwin_per_arch_from_expected() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let krate = CrateConfig {
        universal_binaries: Some(vec![UniversalBinaryConfig {
            replace: Some(true),
            ..Default::default()
        }]),
        ..demo_crate_with_targets(EIGHT_PLATFORM_DEFAULTS, EIGHT_PLATFORM_MUSL)
    };
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![krate])
        .build();
    // No aarch64-apple-darwin / x86_64-apple-darwin artifacts — lipo consumed
    // them. Present everything else, including the universal artifact under
    // the npm-unrecognized "darwin-universal" target (contributes nothing).
    add_binary(&mut ctx, tmp.path(), "x86_64-pc-windows-msvc", "demo.exe");
    add_binary(&mut ctx, tmp.path(), "aarch64-pc-windows-msvc", "demo.exe");
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-gnu", "demo");
    add_binary(&mut ctx, tmp.path(), "aarch64-unknown-linux-gnu", "demo");
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-musl", "demo");
    add_binary(&mut ctx, tmp.path(), "aarch64-unknown-linux-musl", "demo");
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::UniversalBinary,
        path: tmp.path().join("demo-universal"),
        name: "demo".to_string(),
        target: Some("darwin-universal".to_string()),
        crate_name: "demo".to_string(),
        metadata: std::collections::HashMap::new(),
        size: None,
    });

    let layout = generate_layout(
        &ctx,
        &opt_cfg(),
        "demo",
        "1.2.3",
        None,
        &ctx.logger("publish"),
    )
    .expect("replace:true must retire the darwin per-arch expectation, not false-abort");
    let names: Vec<&str> = layout.platforms.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names.len(), 6, "{names:?}");
}

/// Regression guard: without `replace: true` (unset/false), the
/// darwin per-arch targets remain fully expected; a missing per-arch artifact
/// must still hard-error.
#[test]
fn optional_deps_universal_replace_false_still_expects_darwin_per_arch() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let krate = CrateConfig {
        universal_binaries: Some(vec![UniversalBinaryConfig {
            replace: Some(false),
            ..Default::default()
        }]),
        ..demo_crate_with_targets(EIGHT_PLATFORM_DEFAULTS, EIGHT_PLATFORM_MUSL)
    };
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![krate])
        .build();
    // Drop only x86_64-apple-darwin — replace:false must not subtract it.
    add_binary(&mut ctx, tmp.path(), "aarch64-apple-darwin", "demo");
    add_binary(&mut ctx, tmp.path(), "x86_64-pc-windows-msvc", "demo.exe");
    add_binary(&mut ctx, tmp.path(), "aarch64-pc-windows-msvc", "demo.exe");
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-gnu", "demo");
    add_binary(&mut ctx, tmp.path(), "aarch64-unknown-linux-gnu", "demo");
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-musl", "demo");
    add_binary(&mut ctx, tmp.path(), "aarch64-unknown-linux-musl", "demo");

    let err = generate_layout(
        &ctx,
        &opt_cfg(),
        "demo",
        "1.2.3",
        None,
        &ctx.logger("publish"),
    )
    .expect_err("replace:false must not exempt darwin-x64 from the expected set");
    assert!(err.to_string().contains("darwin-x64"), "{err}");
}

/// An `ids:`-narrowed `universal_binaries[]`
/// entry that never reaches the darwin builds must NOT retire darwin from the
/// expected set: `effective_ids` filters `by_kind_and_crate` down to only the
/// matched builds before lipo's arm64/x86_64 search
/// (`stage-build/src/universal.rs::build_universal_binary`), so when `ids:`
/// names a non-darwin build, lipo's own both-required precondition can never
/// be satisfied — it never runs, `replace` never fires, and the darwin
/// per-arch artifacts ship completely normally. A gate that unconditionally
/// subtracts on `replace: Some(true)` would silently narrow
/// `optionalDependencies` here exactly like a dropped shard (the v0.19.0-class
/// bug); this must still hard-error when a darwin artifact is missing.
#[test]
fn optional_deps_universal_ids_narrowed_to_non_darwin_build_still_expects_darwin_pair() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let krate = CrateConfig {
        builds: Some(vec![
            BuildConfig {
                id: Some("linux-build".to_string()),
                binary: Some("demo".to_string()),
                targets: Some(
                    EIGHT_PLATFORM_MUSL
                        .iter()
                        .chain(EIGHT_PLATFORM_DEFAULTS[4..].iter())
                        .map(|s| s.to_string())
                        .collect(),
                ),
                ..Default::default()
            },
            BuildConfig {
                binary: Some("demo".to_string()),
                targets: Some(
                    EIGHT_PLATFORM_DEFAULTS
                        .iter()
                        .take(4)
                        .map(|s| s.to_string())
                        .collect(),
                ),
                ..Default::default()
            },
        ]),
        universal_binaries: Some(vec![UniversalBinaryConfig {
            ids: Some(vec!["linux-build".to_string()]),
            replace: Some(true),
            ..Default::default()
        }]),
        ..demo_crate()
    };
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![krate])
        .build();
    // Every configured target present EXCEPT x86_64-apple-darwin — simulating
    // exactly the dropped-shard scenario the completeness gate exists to catch.
    // `ids: [linux-build]` never selects a darwin build, so lipo's
    // both-required precondition is unreachable and `replace` never fires;
    // the missing darwin artifact must still be reported.
    add_binary(&mut ctx, tmp.path(), "aarch64-apple-darwin", "demo");
    add_binary(&mut ctx, tmp.path(), "x86_64-pc-windows-msvc", "demo.exe");
    add_binary(&mut ctx, tmp.path(), "aarch64-pc-windows-msvc", "demo.exe");
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-gnu", "demo");
    add_binary(&mut ctx, tmp.path(), "aarch64-unknown-linux-gnu", "demo");
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-musl", "demo");
    add_binary(&mut ctx, tmp.path(), "aarch64-unknown-linux-musl", "demo");

    let err = generate_layout(
        &ctx,
        &opt_cfg(),
        "demo",
        "1.2.3",
        None,
        &ctx.logger("publish"),
    )
    .expect_err(
        "ids: narrowed to a non-darwin build must not retire darwin-x64 from the expected set",
    );
    assert!(err.to_string().contains("darwin-x64"), "{err}");
}

/// A crate whose target set names only ONE
/// darwin triple can never satisfy lipo's both-required precondition
/// (`build_universal_binary` early-returns, no-op, when either arm64/x86_64 is
/// absent), so `replace` never fires and that one darwin package ships
/// unexpected. The gate must not retire it from the expected set either.
#[test]
fn optional_deps_universal_only_one_darwin_triple_configured_still_expects_it() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let krate = CrateConfig {
        builds: Some(vec![BuildConfig {
            binary: Some("demo".to_string()),
            // No x86_64-apple-darwin anywhere in this crate's target set.
            targets: Some(
                std::iter::once("aarch64-apple-darwin".to_string())
                    .chain(EIGHT_PLATFORM_DEFAULTS[2..].iter().map(|s| s.to_string()))
                    .chain(EIGHT_PLATFORM_MUSL.iter().map(|s| s.to_string()))
                    .collect(),
            ),
            ..Default::default()
        }]),
        universal_binaries: Some(vec![UniversalBinaryConfig {
            replace: Some(true),
            ..Default::default()
        }]),
        ..demo_crate()
    };
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![krate])
        .build();
    // aarch64-apple-darwin (the crate's only configured darwin triple) is
    // missing — the requirement for both can't be met (no x86_64-apple-darwin
    // in the target set at all), so `replace` could never have fired; the
    // gate must still expect and report it.
    add_binary(&mut ctx, tmp.path(), "x86_64-pc-windows-msvc", "demo.exe");
    add_binary(&mut ctx, tmp.path(), "aarch64-pc-windows-msvc", "demo.exe");
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-gnu", "demo");
    add_binary(&mut ctx, tmp.path(), "aarch64-unknown-linux-gnu", "demo");
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-musl", "demo");
    add_binary(&mut ctx, tmp.path(), "aarch64-unknown-linux-musl", "demo");

    let err = generate_layout(
        &ctx,
        &opt_cfg(),
        "demo",
        "1.2.3",
        None,
        &ctx.logger("publish"),
    )
    .expect_err(
        "a crate configured with only one darwin triple must still expect it — lipo's \
         both-required precondition can never be met, so replace can never have fired",
    );
    assert!(err.to_string().contains("darwin-arm64"), "{err}");
}

/// A single explicit-id build (`id: cli`) paired with a `universal_binaries[]`
/// entry that sets `replace: true` and leaves `ids:` unset: the default id
/// resolution (mirroring `stage-build/src/universal.rs::resolve_default_unibin_ids`)
/// falls through to the project/crate name, which matches no build's own id
/// here — lipo's implicit `ids:` filter can never select this build, so its
/// both-required precondition is unreachable and `replace` never actually
/// fires. The gate must not retire the darwin pair from the expected set on
/// this entry; a genuinely dropped darwin artifact must still hard-error.
#[test]
fn optional_deps_universal_default_ids_resolve_to_non_matching_build_still_expects_darwin_pair() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let krate = CrateConfig {
        builds: Some(vec![BuildConfig {
            id: Some("cli".to_string()),
            binary: Some("demo".to_string()),
            targets: Some(
                EIGHT_PLATFORM_DEFAULTS
                    .iter()
                    .chain(EIGHT_PLATFORM_MUSL.iter())
                    .map(|s| s.to_string())
                    .collect(),
            ),
            ..Default::default()
        }]),
        universal_binaries: Some(vec![UniversalBinaryConfig {
            replace: Some(true),
            ..Default::default()
        }]),
        ..demo_crate()
    };
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![krate])
        .build();
    // x86_64-apple-darwin is genuinely dropped; every other configured target
    // is present, including the OTHER darwin triple — lipo's own
    // both-required precondition could never have retired it (see above), so
    // the gate must still catch this exactly like any other dropped shard.
    add_binary(&mut ctx, tmp.path(), "aarch64-apple-darwin", "demo");
    add_binary(&mut ctx, tmp.path(), "x86_64-pc-windows-msvc", "demo.exe");
    add_binary(&mut ctx, tmp.path(), "aarch64-pc-windows-msvc", "demo.exe");
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-gnu", "demo");
    add_binary(&mut ctx, tmp.path(), "aarch64-unknown-linux-gnu", "demo");
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-musl", "demo");
    add_binary(&mut ctx, tmp.path(), "aarch64-unknown-linux-musl", "demo");

    let err = generate_layout(
        &ctx,
        &opt_cfg(),
        "demo",
        "1.2.3",
        None,
        &ctx.logger("publish"),
    )
    .expect_err(
        "an ids-unset universal_binaries entry whose default id matches no build must not \
         retire the darwin pair from the expected set",
    );
    assert!(err.to_string().contains("darwin-x64"), "{err}");
}

/// A `build.id:` set to a template string is stamped RAW on the build's
/// artifact metadata by `stage-build` (only the `binary`-fallback id is ever
/// rendered); an `ids:` list naming the RENDERED form of that template can
/// therefore never match this build in production, so lipo's `ids:`
/// narrowing never selects it and `replace` never fires. The gate must
/// compare the same raw, unrendered string, or it would retire the
/// darwin pair on a match production itself can never make.
#[test]
fn optional_deps_universal_ids_compares_raw_explicit_build_id_not_rendered() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let krate = CrateConfig {
        builds: Some(vec![BuildConfig {
            id: Some("{{ .ProjectName }}-cli".to_string()),
            binary: Some("demo".to_string()),
            targets: Some(
                EIGHT_PLATFORM_DEFAULTS
                    .iter()
                    .chain(EIGHT_PLATFORM_MUSL.iter())
                    .map(|s| s.to_string())
                    .collect(),
            ),
            ..Default::default()
        }]),
        universal_binaries: Some(vec![UniversalBinaryConfig {
            // The RENDERED form of the build's templated id ("demo-cli") —
            // never what production's raw artifact-metadata comparison
            // actually sees ("{{ .ProjectName }}-cli").
            ids: Some(vec!["demo-cli".to_string()]),
            replace: Some(true),
            ..Default::default()
        }]),
        ..demo_crate()
    };
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![krate])
        .build();
    add_binary(&mut ctx, tmp.path(), "aarch64-apple-darwin", "demo");
    add_binary(&mut ctx, tmp.path(), "x86_64-pc-windows-msvc", "demo.exe");
    add_binary(&mut ctx, tmp.path(), "aarch64-pc-windows-msvc", "demo.exe");
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-gnu", "demo");
    add_binary(&mut ctx, tmp.path(), "aarch64-unknown-linux-gnu", "demo");
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-musl", "demo");
    add_binary(&mut ctx, tmp.path(), "aarch64-unknown-linux-musl", "demo");

    let err = generate_layout(
        &ctx,
        &opt_cfg(),
        "demo",
        "1.2.3",
        None,
        &ctx.logger("publish"),
    )
    .expect_err(
        "ids: naming the rendered form of a templated build.id must not match the raw id, \
         so the darwin pair must remain expected",
    );
    assert!(err.to_string().contains("darwin-x64"), "{err}");
}

/// `BuildConfig.skip: true` means stage-build never compiles that
/// build's targets; the gate must not expect artifacts for them.
#[test]
fn optional_deps_skip_true_build_targets_not_expected() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let krate = CrateConfig {
        builds: Some(vec![
            BuildConfig {
                binary: Some("demo".to_string()),
                targets: Some(vec![
                    "aarch64-apple-darwin".to_string(),
                    "x86_64-apple-darwin".to_string(),
                ]),
                skip: Some(StringOrBool::Bool(true)),
                ..Default::default()
            },
            BuildConfig {
                binary: Some("demo".to_string()),
                targets: Some(
                    EIGHT_PLATFORM_DEFAULTS[2..]
                        .iter()
                        .map(|s| s.to_string())
                        .chain(EIGHT_PLATFORM_MUSL.iter().map(|s| s.to_string()))
                        .collect(),
                ),
                ..Default::default()
            },
        ]),
        ..demo_crate()
    };
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![krate])
        .build();
    // No darwin artifacts at all — the skip:true build never produced them.
    for t in EIGHT_PLATFORM_DEFAULTS[2..]
        .iter()
        .chain(EIGHT_PLATFORM_MUSL)
    {
        let basename = if t.contains("windows") {
            "demo.exe"
        } else {
            "demo"
        };
        add_binary(&mut ctx, tmp.path(), t, basename);
    }

    let layout = generate_layout(
        &ctx,
        &opt_cfg(),
        "demo",
        "1.2.3",
        None,
        &ctx.logger("publish"),
    )
    .expect("skip:true build's targets must not be expected");
    let names: Vec<&str> = layout.platforms.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names.len(), 6, "{names:?}");
}

// Per-crate dispatch scope: `crate_universe()` returns every
// configured crate, but a per-crate workspace run's `ctx.artifacts` only
// carries the dispatched crate's binaries. An `npms[]` entry without `ids:`
// must intersect its expected-crate scope with `ctx.options.selected_crates`
// (the same field `publisher_helpers::effective_publish_crates` reads) so a
// sibling crate outside this run's dispatch scope cannot inflate the
// expected set. Proven across all three config modes: single-crate,
// lockstep (multi-crate, implicit-all), per-crate (multi-crate,
// `selected_crates` narrows to one).

fn sibling_crate(name: &str, targets: &[&str]) -> CrateConfig {
    CrateConfig {
        name: name.to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        builds: Some(vec![BuildConfig {
            binary: Some(name.to_string()),
            targets: Some(targets.iter().map(|s| s.to_string()).collect()),
            ..Default::default()
        }]),
        ..Default::default()
    }
}

/// Single-crate mode (one crate configured, `selected_crates` empty):
/// baseline already covered by the tests above, checked here explicitly so
/// the three-mode matrix is visible in one place.
#[test]
fn optional_deps_single_crate_mode_all_expected_present() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let krate = sibling_crate("demo", &["x86_64-unknown-linux-gnu", "x86_64-apple-darwin"]);
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![krate])
        .build();
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-gnu", "demo");
    add_binary(&mut ctx, tmp.path(), "x86_64-apple-darwin", "demo");

    let layout = generate_layout(
        &ctx,
        &opt_cfg(),
        "demo",
        "1.2.3",
        None,
        &ctx.logger("publish"),
    )
    .expect("layout");
    assert_eq!(layout.platforms.len(), 2);
}

/// Lockstep mode (multiple crates, `selected_crates` empty — implicit-all):
/// an `ids`-less entry expects the UNION of every crate's targets, so both
/// crates' artifacts must be present.
#[test]
fn optional_deps_lockstep_mode_expects_union_across_crates() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let demo = sibling_crate("demo", &["x86_64-unknown-linux-gnu"]);
    let sibling = sibling_crate("sibling", &["x86_64-apple-darwin"]);
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![demo, sibling])
        .build();
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-gnu", "demo");
    // Sibling crate's target intentionally absent — lockstep mode must
    // report it, since every crate is in scope for an implicit-all entry.
    let err = generate_layout(
        &ctx,
        &opt_cfg(),
        "demo",
        "1.2.3",
        None,
        &ctx.logger("publish"),
    )
    .expect_err("lockstep mode must expect the sibling crate's target too");
    assert!(err.to_string().contains("darwin-x64"), "{err}");
}

/// Per-crate mode (multiple crates, `selected_crates` narrowed to one): an
/// `ids`-less entry must NOT expect a sibling crate's targets when that
/// sibling was never dispatched this run — it contributed no artifacts and
/// was never going to.
#[test]
fn optional_deps_per_crate_mode_sibling_extra_target_not_false_abort() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let demo = sibling_crate("demo", &["x86_64-unknown-linux-gnu"]);
    let sibling = sibling_crate("sibling", &["x86_64-apple-darwin"]);
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![demo, sibling])
        .selected_crates(vec!["demo".to_string()])
        .build();
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-gnu", "demo");

    let layout = generate_layout(
        &ctx,
        &opt_cfg(),
        "demo",
        "1.2.3",
        None,
        &ctx.logger("publish"),
    )
    .expect("per-crate dispatch scope must exclude the undispatched sibling's target");
    assert_eq!(layout.platforms.len(), 1);
}

// platform_name_template + skip_metapackage

#[test]
fn parse_platform_name_template_and_skip_metapackage() {
    let yaml = r#"
project_name: demo
crates:
  - name: demo
    path: .
    tag_template: "v{{ .Version }}"
npms:
  - metapackage: git-cliff
    platform_name_template: "git-cliff-{{ Os }}-{{ NpmCpu }}"
    skip_metapackage: true
    libc_aware: false
"#;
    let cfg: Config = serde_yaml_ng::from_str(yaml).expect("parse npms");
    let entry = &cfg.npms.as_ref().unwrap()[0];
    assert_eq!(
        entry.platform_name_template.as_deref(),
        Some("git-cliff-{{ Os }}-{{ NpmCpu }}")
    );
    assert!(matches!(
        entry.skip_metapackage,
        Some(StringOrBool::Bool(true))
    ));

    // Templated skip_metapackage parses as the string form, like `skip`.
    let yaml_tmpl = r#"
project_name: demo
crates:
  - name: demo
    path: .
    tag_template: "v{{ .Version }}"
npms:
  - scope: "@anodizer"
    skip_metapackage: "{{ .IsSnapshot }}"
"#;
    let cfg: Config = serde_yaml_ng::from_str(yaml_tmpl).expect("parse templated");
    assert!(matches!(
        cfg.npms.as_ref().unwrap()[0].skip_metapackage,
        Some(StringOrBool::String(_))
    ));
}

#[test]
fn platform_name_template_names_packages_git_cliff_style() {
    let (tmp, mut ctx) = optional_deps_ctx();
    add_binary(&mut ctx, tmp.path(), "aarch64-apple-darwin", "demo");
    let cfg = NpmConfig {
        scope: None,
        metapackage: Some("git-cliff".into()),
        bin: Some("git-cliff".into()),
        platform_name_template: Some("git-cliff-{{ Os }}-{{ NpmCpu }}".into()),
        libc_aware: false,
        ..Default::default()
    };
    let layout =
        generate_layout(&ctx, &cfg, "demo", "1.2.3", None, &ctx.logger("publish")).expect("layout");
    let names: Vec<&str> = layout.platforms.iter().map(|p| p.name.as_str()).collect();
    // `Os` is anodizer's target mapping (windows; npm says win32); `NpmCpu` is npm's.
    assert!(names.contains(&"git-cliff-linux-x64"), "{names:?}");
    assert!(names.contains(&"git-cliff-darwin-x64"), "{names:?}");
    assert!(names.contains(&"git-cliff-darwin-arm64"), "{names:?}");
    assert!(names.contains(&"git-cliff-windows-x64"), "{names:?}");

    // The npm selector FIELDS keep npm tokens regardless of the name template.
    let win = layout
        .platforms
        .iter()
        .find(|p| p.name == "git-cliff-windows-x64")
        .expect("windows pkg");
    let j: serde_json::Value = serde_json::from_str(&win.package_json).expect("json");
    assert_eq!(j["name"], "git-cliff-windows-x64");
    assert_eq!(j["os"], serde_json::json!(["win32"]));

    // The metapackage's optionalDependencies list the templated names.
    let meta_j: serde_json::Value =
        serde_json::from_str(&meta_files(&layout).package_json).expect("json");
    let opt = meta_j["optionalDependencies"].as_object().expect("deps");
    assert!(opt.contains_key("git-cliff-windows-x64"), "{opt:?}");
}

#[test]
fn platform_name_template_scope_prefixes_unscoped_render() {
    let (_tmp, ctx) = optional_deps_ctx();
    let cfg = NpmConfig {
        platform_name_template: Some("cli-{{ NpmOs }}-{{ NpmCpu }}".into()),
        libc_aware: false,
        ..opt_cfg()
    };
    let layout =
        generate_layout(&ctx, &cfg, "demo", "1.2.3", None, &ctx.logger("publish")).expect("layout");
    let names: Vec<&str> = layout.platforms.iter().map(|p| p.name.as_str()).collect();
    assert!(names.contains(&"@anodizer/cli-linux-x64"), "{names:?}");
    assert!(names.contains(&"@anodizer/cli-win32-x64"), "{names:?}");
}

#[test]
fn platform_name_template_collision_errors_with_names() {
    // libc_aware (default true) keeps musl + glibc as distinct platforms, but
    // the template omits NpmLibc — both render `demo-linux-x64`.
    let (_tmp, ctx) = optional_deps_ctx();
    let cfg = NpmConfig {
        scope: None,
        platform_name_template: Some("demo-{{ NpmOs }}-{{ NpmCpu }}".into()),
        ..opt_cfg()
    };
    let err = generate_layout(&ctx, &cfg, "demo", "1.2.3", None, &ctx.logger("publish"))
        .expect_err("colliding names must error");
    let msg = err.to_string();
    assert!(msg.contains("same package name"), "{msg}");
    assert!(msg.contains("demo-linux-x64"), "{msg}");
}

#[test]
fn platform_name_template_invalid_name_errors() {
    let (_tmp, ctx) = optional_deps_ctx();
    let cfg = NpmConfig {
        scope: None,
        platform_name_template: Some("Demo-{{ NpmOs }}-{{ NpmCpu }}".into()),
        libc_aware: false,
        ..opt_cfg()
    };
    let err = generate_layout(&ctx, &cfg, "demo", "1.2.3", None, &ctx.logger("publish"))
        .expect_err("uppercase npm name must error");
    assert!(
        err.to_string().contains("not a legal npm package name"),
        "{err}"
    );
}

#[test]
fn default_naming_validates_rendered_package_name() {
    // The default `<scope>/<bin>-<suffix>` path must run the same
    // package-name validation as the template path: an uppercase `bin:`
    // yields an illegal npm name and must error at layout time.
    let (_tmp, ctx) = optional_deps_ctx();
    let cfg = NpmConfig {
        bin: Some("Demo".into()),
        ..opt_cfg()
    };
    let err = generate_layout(&ctx, &cfg, "demo", "1.2.3", None, &ctx.logger("publish"))
        .expect_err("uppercase bin must yield an illegal default name");
    assert!(
        err.to_string().contains("not a legal npm package name"),
        "{err}"
    );
}

#[test]
fn bad_scope_errors_identically_on_both_naming_paths() {
    // Scope shape is validated ONCE up front, blaming the scope itself —
    // the same error whether the default scheme or a template names the
    // per-platform packages.
    let (_tmp, ctx) = optional_deps_ctx();
    let default_path = NpmConfig {
        scope: Some("@Acme".into()),
        ..opt_cfg()
    };
    let template_path = NpmConfig {
        scope: Some("@Acme".into()),
        platform_name_template: Some("demo-{{ NpmOs }}-{{ NpmCpu }}-{{ NpmLibc }}".into()),
        ..opt_cfg()
    };
    for cfg in [default_path, template_path] {
        let err = generate_layout(&ctx, &cfg, "demo", "1.2.3", None, &ctx.logger("publish"))
            .expect_err("uppercase scope must error");
        let msg = err.to_string();
        assert!(msg.contains("not a legal npm scope"), "{msg}");
        assert!(msg.contains("@Acme"), "error must blame the scope: {msg}");
    }
}

#[test]
fn scope_missing_at_sign_errors() {
    let (_tmp, ctx) = optional_deps_ctx();
    let cfg = NpmConfig {
        scope: Some("acme".into()),
        ..opt_cfg()
    };
    let err = generate_layout(&ctx, &cfg, "demo", "1.2.3", None, &ctx.logger("publish"))
        .expect_err("scope without '@' must error");
    assert!(err.to_string().contains("not a legal npm scope"), "{err}");
}

#[test]
fn skip_metapackage_emits_platform_packages_only() {
    let (_tmp, ctx) = optional_deps_ctx();
    let cfg = NpmConfig {
        skip_metapackage: Some(StringOrBool::Bool(true)),
        ..opt_cfg()
    };
    let layout =
        generate_layout(&ctx, &cfg, "demo", "1.2.3", None, &ctx.logger("publish")).expect("layout");
    assert!(layout.metapackage_files.is_none(), "no metapackage files");
    assert_eq!(layout.platforms.len(), 4, "all platform packages emitted");
    // The name still resolves (for logging / provenance probing).
    assert_eq!(layout.metapackage, "demo");
}

#[test]
fn skip_metapackage_templated_string_is_rendered() {
    let (_tmp, ctx) = optional_deps_ctx();
    let cfg = NpmConfig {
        skip_metapackage: Some(StringOrBool::String("{{ 1 }}".into())),
        ..opt_cfg()
    };
    let layout =
        generate_layout(&ctx, &cfg, "demo", "1.2.3", None, &ctx.logger("publish")).expect("layout");
    assert!(layout.metapackage_files.is_none(), "'1' renders truthy");

    let cfg_false = NpmConfig {
        skip_metapackage: Some(StringOrBool::Bool(false)),
        ..opt_cfg()
    };
    let layout = generate_layout(
        &ctx,
        &cfg_false,
        "demo",
        "1.2.3",
        None,
        &ctx.logger("publish"),
    )
    .expect("layout");
    assert!(
        layout.metapackage_files.is_some(),
        "false keeps metapackage"
    );
}

/// The rollback burn probe names the packages the publisher pushes: for the
/// same config, `static_published_names` lists every per-platform package
/// `generate_layout` emits, then the metapackage unless `skip_metapackage` is
/// literally true.
#[test]
fn the_burn_probe_names_every_package_the_optional_deps_layout_publishes() {
    use super::static_published_names;
    let tmp = tempfile::TempDir::new().expect("tmp");
    let crate_cfg = demo_crate_with_targets(
        &[
            "x86_64-unknown-linux-gnu",
            "x86_64-apple-darwin",
            "x86_64-pc-windows-msvc",
        ],
        &["x86_64-unknown-linux-musl"],
    );
    let mut ctx = TestContextBuilder::new()
        .sealed_env()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![crate_cfg])
        .build();
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-musl", "demo");
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-gnu", "demo");
    add_binary(&mut ctx, tmp.path(), "x86_64-apple-darwin", "demo");
    add_binary(&mut ctx, tmp.path(), "x86_64-pc-windows-msvc", "demo.exe");
    let published = |cfg: &NpmConfig| -> Vec<String> {
        let layout = generate_layout(&ctx, cfg, "demo", "1.2.3", None, &ctx.logger("publish"))
            .expect("layout");
        let mut names: Vec<String> = layout.platforms.iter().map(|p| p.name.clone()).collect();
        if layout.metapackage_files.is_some() {
            names.push(layout.metapackage.clone());
        }
        names
    };
    let cases = [
        ("libc-aware", opt_cfg()),
        (
            "one linux package per cpu",
            NpmConfig {
                libc_aware: false,
                ..opt_cfg()
            },
        ),
        (
            "targets narrowed",
            NpmConfig {
                targets: Some(vec!["x86_64-apple-darwin".into()]),
                ..opt_cfg()
            },
        ),
        (
            "skip_metapackage: true",
            NpmConfig {
                skip_metapackage: Some(StringOrBool::Bool(true)),
                ..opt_cfg()
            },
        ),
        (
            "the npm page's unscoped platform_name_template",
            NpmConfig {
                scope: None,
                metapackage: Some("myapp".into()),
                bin: Some("myapp".into()),
                libc_aware: false,
                platform_name_template: Some("myapp-{{ Os }}-{{ NpmCpu }}".into()),
                ..Default::default()
            },
        ),
        (
            "the npm page's git-cliff platform_name_template",
            NpmConfig {
                scope: None,
                metapackage: Some("git-cliff".into()),
                bin: None,
                libc_aware: false,
                platform_name_template: Some("git-cliff-{{ Os }}-{{ NpmCpu }}".into()),
                targets: Some(vec![
                    "x86_64-unknown-linux-gnu".into(),
                    "x86_64-pc-windows-msvc".into(),
                    "x86_64-apple-darwin".into(),
                ]),
                ..Default::default()
            },
        ),
        (
            "a scoped template reading every target variable",
            NpmConfig {
                platform_name_template: Some(
                    "{{ .Os }}-{{ .Arch }}-{{ NpmOs }}-{{ NpmCpu }}-{{ NpmLibc }}-{{ Amd64 }}"
                        .into(),
                ),
                ..opt_cfg()
            },
        ),
    ];
    for (label, cfg) in cases {
        let mut want = published(&cfg);
        want.sort();
        let mut got = static_published_names(&ctx.config, "demo", &cfg).expect(label);
        got.sort();
        assert_eq!(got, want, "{label}");
    }
    assert_eq!(
        static_published_names(&ctx.config, "demo", &opt_cfg()).unwrap(),
        [
            "@anodizer/demo-darwin-x64",
            "@anodizer/demo-linux-x64-glibc",
            "@anodizer/demo-linux-x64-musl",
            "@anodizer/demo-win32-x64",
            "demo",
        ]
    );

    // A templated skip_metapackage may publish the metapackage, so the probe
    // asks about it too.
    let templated_skip = NpmConfig {
        skip_metapackage: Some(StringOrBool::String("{{ .IsSnapshot }}".into())),
        ..opt_cfg()
    };
    assert_eq!(
        static_published_names(&ctx.config, "demo", &templated_skip)
            .unwrap()
            .last()
            .map(String::as_str),
        Some("demo")
    );

    // With no scope the publisher refuses the entry before any publish, so
    // only the metapackage name is asked about.
    let unscoped = NpmConfig {
        scope: None,
        ..opt_cfg()
    };
    assert_eq!(
        static_published_names(&ctx.config, "demo", &unscoped).unwrap(),
        ["demo"]
    );

    // A name only a release run can render fails closed, naming why and the
    // variable the render could not read.
    let unresolvable = [
        (
            NpmConfig {
                platform_name_template: Some("{{ .Env.PKG_PREFIX }}-{{ .Os }}".into()),
                ..opt_cfg()
            },
            "reads [Env], which only a release run provides",
        ),
        (
            NpmConfig {
                platform_name_template: Some("demo-{{ .Os }}-{{ .Version }}".into()),
                ..opt_cfg()
            },
            "its platform_name_template reads [Version], which only a release run provides",
        ),
        (
            NpmConfig {
                metapackage: Some("{{ .ProjectName }}".into()),
                bin: None,
                ..opt_cfg()
            },
            "template expression",
        ),
    ];
    for (cfg, needle) in unresolvable {
        let err = static_published_names(&ctx.config, "demo", &cfg).unwrap_err();
        assert!(!err.contains('\n'), "one line: {err}");
        assert!(err.contains(needle), "{needle}: {err}");
    }
}

#[test]
fn skip_metapackage_rejected_in_postinstall_mode() {
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .crates(vec![demo_crate()])
        .build();
    let cfg = NpmConfig {
        skip_metapackage: Some(StringOrBool::Bool(true)),
        ..npm_cfg()
    };
    let mut targets = Vec::new();
    let err = publish_to_npm(&ctx, &cfg, "demo", &ctx.logger("publish"), &mut targets)
        .expect_err("postinstall + skip_metapackage must error");
    assert!(err.to_string().contains("skip_metapackage"), "{err}");
    assert!(targets.is_empty());
}

#[test]
fn platform_name_template_rejected_in_postinstall_mode() {
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .crates(vec![demo_crate()])
        .build();
    let cfg = NpmConfig {
        platform_name_template: Some("demo-{{ NpmOs }}".into()),
        ..npm_cfg()
    };
    let mut targets = Vec::new();
    let err = publish_to_npm(&ctx, &cfg, "demo", &ctx.logger("publish"), &mut targets)
        .expect_err("postinstall + platform_name_template must error");
    assert!(err.to_string().contains("platform_name_template"), "{err}");
    assert!(targets.is_empty());
}

#[test]
fn postinstall_inert_optional_deps_only_values_do_not_error() {
    // The mode gate evaluates VALUES: `skip_metapackage: false`
    // and a whitespace-only `platform_name_template` are inert in postinstall
    // mode. With no archive artifacts the publish refuses for that reason
    // alone; an error naming the mode gate means it fired on mere presence.
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .crates(vec![demo_crate()])
        .build();
    let cfg = NpmConfig {
        skip_metapackage: Some(StringOrBool::Bool(false)),
        platform_name_template: Some("   ".into()),
        ..npm_cfg()
    };
    let mut targets = Vec::new();
    let err = publish_to_npm(&ctx, &cfg, "demo", &ctx.logger("publish"), &mut targets)
        .expect_err("no archive to download");
    assert!(
        err.to_string().contains("has no archive artifacts"),
        "{err:#}"
    );
    assert!(targets.is_empty());
}

#[test]
fn postinstall_falsey_skip_metapackage_template_is_inert() {
    // A template rendering falsey/empty is inert, same as `false`.
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .crates(vec![demo_crate()])
        .build();
    let cfg = NpmConfig {
        skip_metapackage: Some(StringOrBool::String("".into())),
        ..npm_cfg()
    };
    let mut targets = Vec::new();
    let err = publish_to_npm(&ctx, &cfg, "demo", &ctx.logger("publish"), &mut targets)
        .expect_err("no archive to download");
    assert!(
        err.to_string().contains("has no archive artifacts"),
        "{err:#}"
    );
}

#[test]
fn postinstall_gate_names_every_offending_field() {
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .crates(vec![demo_crate()])
        .build();
    let cfg = NpmConfig {
        skip_metapackage: Some(StringOrBool::Bool(true)),
        platform_name_template: Some("demo-{{ NpmOs }}".into()),
        ..npm_cfg()
    };
    let mut targets = Vec::new();
    let err = publish_to_npm(&ctx, &cfg, "demo", &ctx.logger("publish"), &mut targets)
        .expect_err("both active optional-deps-only fields must error");
    let msg = err.to_string();
    assert!(msg.contains("skip_metapackage"), "{msg}");
    assert!(msg.contains("platform_name_template"), "{msg}");
}

// Workspace per-crate config mode

#[test]
fn optional_deps_filters_by_ids_for_workspace_per_crate() {
    // Two crates' binaries in the artifact set; `ids: [demo]` selects only the
    // demo crate's binaries so a per-crate npms entry stays scoped.
    let tmp = tempfile::TempDir::new().expect("tmp");
    let mut ctx = TestContextBuilder::new()
        .project_name("ws")
        .tag("v1.2.3")
        .crates(vec![
            demo_crate(),
            CrateConfig {
                name: "other".to_string(),
                path: "other".to_string(),
                tag_template: Some("v{{ .Version }}".to_string()),
                ..Default::default()
            },
        ])
        .build();
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-musl", "demo");
    // An `other`-crate binary that must NOT appear in the demo metapackage.
    let other_path = tmp.path().join("other-linux");
    std::fs::write(&other_path, b"ELF-other").expect("write");
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::UploadableBinary,
        path: other_path,
        name: "other".to_string(),
        target: Some("aarch64-apple-darwin".to_string()),
        crate_name: "other".to_string(),
        metadata: std::collections::HashMap::new(),
        size: None,
    });

    let cfg = NpmConfig {
        ids: Some(vec!["demo".into()]),
        ..opt_cfg()
    };
    let layout =
        generate_layout(&ctx, &cfg, "demo", "1.2.3", None, &ctx.logger("publish")).expect("layout");
    assert_eq!(
        layout.platforms.len(),
        1,
        "only the demo binary is selected"
    );
    assert_eq!(layout.platforms[0].name, "@anodizer/demo-linux-x64-musl");
}

// targets: allowlist (git-cliff shape — publish a subset of the built targets)

/// The six targets git-cliff publishes to npm.
const GIT_CLIFF_SIX: &[&str] = &[
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-pc-windows-msvc",
    "aarch64-pc-windows-msvc",
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
];

/// Add an `UploadableBinary` for one crate + target (crate-name-parametric
/// sibling of [`add_binary`], which hardcodes `"demo"`).
fn add_binary_for(
    ctx: &mut anodizer_core::context::Context,
    dir: &std::path::Path,
    crate_name: &str,
    target: &str,
) {
    let path = dir.join(format!("{crate_name}-{target}"));
    std::fs::write(&path, format!("ELF-{crate_name}-{target}").as_bytes()).expect("write binary");
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::UploadableBinary,
        path,
        name: "git-cliff".to_string(),
        target: Some(target.to_string()),
        crate_name: crate_name.to_string(),
        metadata: std::collections::HashMap::new(),
        size: None,
    });
}

/// The git-cliff `npms[]` config: template naming, `libc_aware: false`, and the
/// six-target allowlist. `ids` narrows to one crate in the workspace modes.
fn git_cliff_cfg(ids: Option<Vec<String>>) -> NpmConfig {
    NpmConfig {
        metapackage: Some("git-cliff".into()),
        platform_name_template: Some("git-cliff-{{ Os }}-{{ NpmCpu }}".into()),
        libc_aware: false,
        targets: Some(GIT_CLIFF_SIX.iter().map(|s| s.to_string()).collect()),
        ids,
        ..Default::default()
    }
}

/// The six package names the allowlist must yield, in no particular order.
const GIT_CLIFF_EXPECTED: &[&str] = &[
    "git-cliff-linux-x64",
    "git-cliff-linux-arm64",
    "git-cliff-windows-x64",
    "git-cliff-windows-arm64",
    "git-cliff-darwin-x64",
    "git-cliff-darwin-arm64",
];

/// The six real targets PLUS an `ia32` build and a `windows-gnu` build (the
/// latter would COLLIDE with `windows-msvc` on `git-cliff-windows-x64` if the
/// allowlist did not drop it) — the exact shape `targets:` exists to tame.
fn add_git_cliff_binaries(
    ctx: &mut anodizer_core::context::Context,
    dir: &std::path::Path,
    krate: &str,
) {
    for t in GIT_CLIFF_SIX {
        add_binary_for(ctx, dir, krate, t);
    }
    add_binary_for(ctx, dir, krate, "i686-pc-windows-msvc");
    add_binary_for(ctx, dir, krate, "x86_64-pc-windows-gnu");
}

fn assert_git_cliff_six(layout: &OptionalDepsLayout) {
    let mut names: Vec<&str> = layout.platforms.iter().map(|p| p.name.as_str()).collect();
    names.sort_unstable();
    let mut want: Vec<&str> = GIT_CLIFF_EXPECTED.to_vec();
    want.sort_unstable();
    assert_eq!(
        names, want,
        "targets: must yield exactly the six listed packages"
    );
    assert!(
        !names.iter().any(|n| n.contains("ia32")),
        "the i686 build is not in targets: — no ia32 package: {names:?}"
    );
}

/// Single-crate mode: `targets:` restricts the git-cliff build (6 real + i686 +
/// windows-gnu) to exactly the six listed packages — no ia32, no gnu-windows
/// collision.
#[test]
fn targets_allowlist_restricts_to_listed_single_crate() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let mut ctx = TestContextBuilder::new()
        .project_name("git-cliff")
        .tag("v1.2.3")
        .crates(vec![demo_crate()])
        .build();
    add_git_cliff_binaries(&mut ctx, tmp.path(), "demo");
    let layout = generate_layout(
        &ctx,
        &git_cliff_cfg(None),
        "demo",
        "1.2.3",
        None,
        &ctx.logger("publish"),
    )
    .expect("layout");
    assert_git_cliff_six(&layout);
}

/// Lockstep workspace mode: two crates each build all eight targets; `ids:
/// [demo]` + the six-target allowlist still yields exactly the six demo
/// packages (both filters apply).
#[test]
fn targets_allowlist_restricts_to_listed_lockstep_workspace() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let mut ctx = TestContextBuilder::new()
        .project_name("ws")
        .tag("v1.2.3")
        .crates(vec![
            demo_crate(),
            CrateConfig {
                name: "other".to_string(),
                path: "other".to_string(),
                tag_template: Some("v{{ .Version }}".to_string()),
                ..Default::default()
            },
        ])
        .build();
    add_git_cliff_binaries(&mut ctx, tmp.path(), "demo");
    add_git_cliff_binaries(&mut ctx, tmp.path(), "other");
    let layout = generate_layout(
        &ctx,
        &git_cliff_cfg(Some(vec!["demo".into()])),
        "demo",
        "1.2.3",
        None,
        &ctx.logger("publish"),
    )
    .expect("layout");
    assert_git_cliff_six(&layout);
}

/// Per-crate workspace mode: one crate carries its own git-cliff binaries; the
/// allowlist filters within that crate's own build set to the six packages.
#[test]
fn targets_allowlist_restricts_to_listed_per_crate() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let mut ctx = TestContextBuilder::new()
        .project_name("git-cliff")
        .tag("v1.2.3")
        .crates(vec![CrateConfig {
            name: "git-cliff".to_string(),
            path: "git-cliff".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            ..Default::default()
        }])
        .build();
    add_git_cliff_binaries(&mut ctx, tmp.path(), "git-cliff");
    let layout = generate_layout(
        &ctx,
        &git_cliff_cfg(Some(vec!["git-cliff".into()])),
        "git-cliff",
        "1.2.3",
        None,
        &ctx.logger("publish"),
    )
    .expect("layout");
    assert_git_cliff_six(&layout);
}

/// Regression guard: `targets: None` (the default) is unchanged — every built
/// target still becomes a package (the standard 4-target layout).
#[test]
fn targets_allowlist_none_is_unchanged() {
    let (_tmp, ctx) = optional_deps_ctx();
    let cfg = opt_cfg();
    assert!(cfg.targets.is_none(), "opt_cfg has no allowlist");
    let layout =
        generate_layout(&ctx, &cfg, "demo", "1.2.3", None, &ctx.logger("publish")).expect("layout");
    assert_eq!(
        layout.platforms.len(),
        4,
        "unfiltered layout keeps all four built targets"
    );
}

/// The postinstall path honours `targets:` too: only the listed target's
/// download entry survives.
#[test]
fn targets_allowlist_filters_postinstall_binaries() {
    let ctx = ctx_with_archives(); // linux-gnu + darwin-arm64 archives
    let cfg = NpmConfig {
        targets: Some(vec!["x86_64-unknown-linux-gnu".into()]),
        ..npm_cfg()
    };
    let bins =
        collect_platform_binaries(&ctx, &cfg, "anodizer-demo", "1.2.3", &ctx.logger("publish"))
            .expect("collect");
    assert_eq!(bins.len(), 1, "only the listed target survives");
    assert_eq!(bins[0].os, "linux");
    assert_eq!(bins[0].cpu, "x64");
}

/// Config-time validation: a `targets:` triple that no selected build produces
/// is a Blocker naming the offending triple.
#[test]
fn targets_allowlist_unbuilt_triple_blocks() {
    use anodizer_core::config::BuildConfig;
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![CrateConfig {
            name: "demo".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            builds: Some(vec![BuildConfig {
                binary: Some("demo".into()),
                targets: Some(vec!["x86_64-unknown-linux-gnu".into()]),
                ..Default::default()
            }]),
            ..Default::default()
        }])
        .build();
    let targets = vec![
        "x86_64-unknown-linux-gnu".to_string(),
        "x86_64-foo-bar".to_string(),
    ];
    let check =
        crate::publisher_helpers::targets_allowlist_check(&ctx, Some(&targets), None, "npm");
    match check {
        PreflightCheck::Blocker(m) => {
            assert!(
                m.contains("x86_64-foo-bar"),
                "names the offending triple: {m}"
            );
            assert!(m.contains("npm"), "labels the publisher: {m}");
            assert!(
                !m.contains("x86_64-unknown-linux-gnu"),
                "the built triple is not flagged: {m}"
            );
        }
        other => panic!("expected Blocker, got {other:?}"),
    }
}

/// A fully-satisfied allowlist passes validation.
#[test]
fn targets_allowlist_all_built_passes() {
    use anodizer_core::config::BuildConfig;
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![CrateConfig {
            name: "demo".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            builds: Some(vec![BuildConfig {
                binary: Some("demo".into()),
                targets: Some(GIT_CLIFF_SIX.iter().map(|s| s.to_string()).collect()),
                ..Default::default()
            }]),
            ..Default::default()
        }])
        .build();
    let targets: Vec<String> = GIT_CLIFF_SIX.iter().map(|s| s.to_string()).collect();
    assert!(matches!(
        crate::publisher_helpers::targets_allowlist_check(&ctx, Some(&targets), None, "npm"),
        PreflightCheck::Pass
    ));
}

/// A crate with no explicit `builds:` block but a real `src/main.rs` gets a
/// synthesized default build over `defaults.targets`, so a `targets:` allowlist
/// naming one of those triples must Pass. Guards against re-deriving the
/// universe from `c.builds` (which is `None` here and would false-block).
#[test]
fn targets_allowlist_synthesized_default_build_passes() {
    use anodizer_core::config::Defaults;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.0.0\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
    let default_targets = vec![
        "x86_64-unknown-linux-gnu".to_string(),
        "aarch64-apple-darwin".to_string(),
    ];
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .defaults(Defaults {
            targets: Some(default_targets),
            ..Default::default()
        })
        .crates(vec![CrateConfig {
            name: "demo".to_string(),
            path: dir.path().to_str().unwrap().to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            builds: None,
            ..Default::default()
        }])
        .build();
    let targets = vec!["aarch64-apple-darwin".to_string()];
    assert!(
        matches!(
            crate::publisher_helpers::targets_allowlist_check(&ctx, Some(&targets), None, "npm"),
            PreflightCheck::Pass
        ),
        "synthesized default build produces the allowlisted triple",
    );
}

/// An explicit empty `targets: []` reads as "publish nothing" yet the runtime
/// filter would publish everything — a config mistake, so preflight Blocks.
#[test]
fn targets_allowlist_empty_list_blocks() {
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .build();
    let empty: Vec<String> = Vec::new();
    match crate::publisher_helpers::targets_allowlist_check(&ctx, Some(&empty), None, "npm") {
        PreflightCheck::Blocker(m) => {
            assert!(m.contains("npm"), "labels the publisher: {m}");
            assert!(m.contains("empty"), "explains the empty list: {m}");
        }
        other => panic!("expected Blocker, got {other:?}"),
    }
}

/// serde round-trip: `targets:` deserializes on an `npms[]` entry, defaults to
/// `None`, and `deny_unknown_fields` still accepts it.
#[test]
fn targets_allowlist_config_round_trip() {
    let yaml = r#"
project_name: demo
crates:
  - name: demo
    path: .
    tag_template: "v{{ .Version }}"
npms:
  - metapackage: git-cliff
    platform_name_template: "git-cliff-{{ Os }}-{{ NpmCpu }}"
    libc_aware: false
    targets:
      - x86_64-unknown-linux-gnu
      - aarch64-apple-darwin
"#;
    let cfg: Config = serde_yaml_ng::from_str(yaml).expect("parse npms targets");
    let entry = &cfg.npms.as_ref().unwrap()[0];
    assert_eq!(
        entry.targets.as_deref(),
        Some(
            &[
                "x86_64-unknown-linux-gnu".to_string(),
                "aarch64-apple-darwin".to_string()
            ][..]
        )
    );
    assert!(NpmConfig::default().targets.is_none(), "default is None");
}

// Publisher contract

#[test]
fn npm_publisher_classification() {
    let p = NpmPublisher::new();
    assert_eq!(p.name(), "npm");
    assert_eq!(p.group(), PublisherGroup::Submitter);
    assert!(p.required(), "npm publisher defaults to required=true");
    assert_eq!(p.rollback_scope_needed(), Some("NPM_TOKEN unpublish"));
}

#[test]
fn npm_publisher_required_override_honored() {
    let p = NpmPublisher::with_overrides(Some(false), None);
    assert!(!p.required(), "required: false override must win");
    let p = NpmPublisher::with_overrides(None, None);
    assert!(p.required(), "None falls through to the built-in default");
}

#[test]
fn npm_publisher_preflight_passes() {
    // live-host-ok: no npm entry is configured, so there is no registry field to point at a loopback; the probe runs only for a configured entry
    let ctx = TestContextBuilder::new().sealed_env().build();
    let p = NpmPublisher::new();
    assert!(matches!(
        p.preflight(&ctx).expect("preflight ok"),
        PreflightCheck::Pass
    ));
}

#[test]
fn resolve_token_filters_empty_env_and_reads_set_value() {
    // An exported-but-blank NPM_TOKEN resolves to absent (empty), not `""`
    // masquerading as a token — the gap the shared ladder closes.
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .env("NPM_TOKEN", "")
        .build();
    assert_eq!(
        super::publish::resolve_token(&ctx, &npm_cfg()).unwrap(),
        "",
        "blank NPM_TOKEN is filtered"
    );
    // A populated NPM_TOKEN is read.
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .env("NPM_TOKEN", "npm-tok")
        .build();
    assert_eq!(
        super::publish::resolve_token(&ctx, &npm_cfg()).unwrap(),
        "npm-tok"
    );
}

#[test]
fn preflight_skip_metapackage_without_artifacts_does_not_block() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // No binary artifacts yet (preflight runs before the build): the
    // per-platform name probe is skipped, NOT folded into a false-clean pass
    // that hides real errors — and it must not itself Blocker.
    let mut ctx = TestContextBuilder::new()
        .sealed_env()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![demo_crate()])
        .build();
    let cfg = NpmConfig {
        mode: NpmMode::OptionalDeps,
        scope: Some("@anodizer".into()),
        metapackage: Some("demo".into()),
        bin: Some("demo".into()),
        skip_metapackage: Some(StringOrBool::Bool(true)),
        registry: Some(format!(
            "http://{}/",
            anodizer_core::test_helpers::refusing_addr::refusing_addr()
        )),
        ..Default::default()
    };
    ctx.config.npms = Some(vec![cfg]);
    let got = NpmPublisher::new().preflight(&ctx).expect("preflight");
    assert!(
        !matches!(got, PreflightCheck::Blocker(_)),
        "no-artifacts skip must not Blocker: {got:?}"
    );
}

#[test]
fn preflight_skip_metapackage_layout_error_blocks() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // Artifacts ARE present but the config is invalid (optional-deps mode with
    // no scope and no platform_name_template): generate_layout errors, and
    // preflight must report it as a Blocker.
    let (_tmp, mut ctx) = optional_deps_ctx();
    let cfg = NpmConfig {
        mode: NpmMode::OptionalDeps,
        scope: None,
        metapackage: Some("demo".into()),
        bin: Some("demo".into()),
        skip_metapackage: Some(StringOrBool::Bool(true)),
        registry: Some(format!(
            "http://{}/",
            anodizer_core::test_helpers::refusing_addr::refusing_addr()
        )),
        ..Default::default()
    };
    ctx.config.npms = Some(vec![cfg]);
    match NpmPublisher::new().preflight(&ctx).expect("preflight") {
        PreflightCheck::Blocker(m) => assert!(m.contains("layout is invalid"), "{m}"),
        other => panic!("expected Blocker for an invalid layout, got {other:?}"),
    }
}

// Preflight token severity vs. auth mode

/// A sealed context with one npm entry pointed at `addr`, carrying `token` and
/// the given auth mode. `oidc` seeds the GitHub Actions OIDC request pair;
/// `token: None` configures no token at all, which the sealed (closed, empty)
/// env keeps absent whatever the host exports.
fn preflight_ctx(
    addr: std::net::SocketAddr,
    auth: NpmAuthMode,
    oidc: bool,
    token: Option<&str>,
) -> anodizer_core::context::Context {
    let mut b = TestContextBuilder::new().project_name("proj").sealed_env();
    if oidc {
        b = b
            .env(
                "ACTIONS_ID_TOKEN_REQUEST_URL",
                "https://example.invalid/tok",
            )
            .env("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "req-token");
    }
    let mut ctx = b.build();
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.config.npms = Some(vec![NpmConfig {
        registry: Some(format!("http://{addr}")),
        token: token.map(str::to_string),
        auth,
        name: Some("pkg".into()),
        ..Default::default()
    }]);
    ctx
}

/// `auth: token` has no OIDC fallback, so a dead token is fatal whatever the
/// runner environment offers.
#[test]
fn preflight_invalid_token_blocks_under_auth_token() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, _c) = spawn_oneshot_http_responder(vec![
        canned_http_response("401 Unauthorized", ""),
        canned_http_response("404 Not Found", ""),
    ]);
    let ctx = preflight_ctx(addr, NpmAuthMode::Token, true, Some("stale-token"));
    match NpmPublisher::new().preflight(&ctx).expect("preflight") {
        PreflightCheck::Blocker(m) => assert!(m.contains("npm token invalid or expired"), "{m}"),
        other => panic!("expected Blocker, got {other:?}"),
    }
}

/// `auth: auto` outside an OIDC context has nothing but the token, so a dead
/// token still blocks.
#[test]
fn preflight_invalid_token_blocks_under_auto_without_oidc() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, _c) = spawn_oneshot_http_responder(vec![
        canned_http_response("401 Unauthorized", ""),
        canned_http_response("404 Not Found", ""),
    ]);
    let ctx = preflight_ctx(addr, NpmAuthMode::Auto, false, Some("stale-token"));
    match NpmPublisher::new().preflight(&ctx).expect("preflight") {
        PreflightCheck::Blocker(m) => assert!(m.contains("npm token invalid or expired"), "{m}"),
        other => panic!("expected Blocker, got {other:?}"),
    }
}

/// The regression this severity split fixes: a stale `NPM_TOKEN` on a job with
/// `id-token: write` blocked the whole preflight, so PyPI and crates.io — which
/// never touch that token — did not publish either.
#[test]
fn preflight_invalid_token_warns_under_auto_with_oidc() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, _c) = spawn_oneshot_http_responder(vec![
        canned_http_response("401 Unauthorized", ""),
        canned_http_response("404 Not Found", ""),
    ]);
    let ctx = preflight_ctx(addr, NpmAuthMode::Auto, true, Some("stale-token"));
    match NpmPublisher::new().preflight(&ctx).expect("preflight") {
        PreflightCheck::Warning(m) => {
            assert!(m.contains("existing packages publish via OIDC"), "{m}");
            assert!(m.contains("rotate or remove NPM_TOKEN"), "{m}");
        }
        other => panic!("expected Warning, got {other:?}"),
    }
}

/// `auth: oidc` never reads the token, so preflight must not spend a request
/// validating it: only the version probe reaches the responder.
#[test]
fn preflight_skips_the_whoami_probe_under_auth_oidc() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, calls) =
        spawn_oneshot_http_responder(vec![canned_http_response("404 Not Found", "")]);
    let ctx = preflight_ctx(addr, NpmAuthMode::Oidc, true, Some("stale-token"));
    match NpmPublisher::new().preflight(&ctx).expect("preflight") {
        PreflightCheck::Pass => {}
        other => panic!("expected Pass, got {other:?}"),
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "only the version probe may reach the registry under auth: oidc"
    );
}

/// Three attempts at a 5xx exhaust `RetryPolicy::PREFLIGHT`, which is what the
/// whoami probe reports as `Indeterminate`.
fn unverifiable_whoami_then_version_404() -> Vec<&'static str> {
    let mut r = vec![canned_http_response("500 Internal Server Error", ""); 3];
    r.push(canned_http_response("404 Not Found", ""));
    r
}

/// No token configured and a sealed env: there is nothing to validate, so the
/// whoami probe must not run at all — `auth: token` reaching the registry with
/// an empty `Bearer` would report a dead token that was never set.
#[test]
fn preflight_skips_the_whoami_probe_under_auth_token_without_a_token() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, calls) =
        spawn_oneshot_http_responder(vec![canned_http_response("404 Not Found", "")]);
    let ctx = preflight_ctx(addr, NpmAuthMode::Token, false, None);
    match NpmPublisher::new().preflight(&ctx).expect("preflight") {
        PreflightCheck::Pass => {}
        other => panic!("expected Pass, got {other:?}"),
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "only the version probe may reach the registry with no token configured"
    );
}

/// `auth: token` has no second credential, so `--strict` promoting an
/// unverifiable token to a Blocker is correct there.
#[test]
fn preflight_unverifiable_token_blocks_under_strict_auth_token() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, _c) = spawn_oneshot_http_responder(unverifiable_whoami_then_version_404());
    let mut ctx = preflight_ctx(addr, NpmAuthMode::Token, false, Some("stale-token"));
    ctx.options.strict = true;
    match NpmPublisher::new().preflight(&ctx).expect("preflight") {
        PreflightCheck::Blocker(m) => assert!(m.contains("could not verify npm token"), "{m}"),
        other => panic!("expected Blocker, got {other:?}"),
    }
}

/// The same unverifiable probe under `auth: auto` in an OIDC context stays a
/// Warning even under `--strict`: OIDC still publishes every existing package,
/// and a Blocker would take the sibling publishers down with it.
#[test]
fn preflight_unverifiable_token_warns_under_strict_auto_with_oidc() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, _c) = spawn_oneshot_http_responder(unverifiable_whoami_then_version_404());
    let mut ctx = preflight_ctx(addr, NpmAuthMode::Auto, true, Some("stale-token"));
    ctx.options.strict = true;
    match NpmPublisher::new().preflight(&ctx).expect("preflight") {
        PreflightCheck::Warning(m) => assert!(m.contains("could not verify npm token"), "{m}"),
        other => panic!("expected Warning, got {other:?}"),
    }
}

/// A live token in an OIDC context is the clean case: whoami answers 200, the
/// version is absent, nothing is reported.
#[test]
fn preflight_valid_token_passes_under_auto_with_oidc() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, _c) = spawn_oneshot_http_responder(vec![
        canned_http_response("200 OK", r#"{"username":"me"}"#),
        canned_http_response("404 Not Found", ""),
    ]);
    let ctx = preflight_ctx(addr, NpmAuthMode::Auto, true, Some("live-token"));
    match NpmPublisher::new().preflight(&ctx).expect("preflight") {
        PreflightCheck::Pass => {}
        other => panic!("expected Pass, got {other:?}"),
    }
}

/// `auth: auto` with no token and an OIDC context is the tokenless Trusted
/// Publishing setup: no token exists to probe, and its absence is not a defect.
#[test]
fn preflight_absent_token_passes_under_auto_with_oidc() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, calls) =
        spawn_oneshot_http_responder(vec![canned_http_response("404 Not Found", "")]);
    let ctx = preflight_ctx(addr, NpmAuthMode::Auto, true, None);
    match NpmPublisher::new().preflight(&ctx).expect("preflight") {
        PreflightCheck::Pass => {}
        other => panic!("expected Pass, got {other:?}"),
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "a tokenless OIDC entry must spend no request on whoami"
    );
}

/// A `token:` template that cannot render fails the live publish wherever a
/// token is read, so it is graded exactly like a dead token: a Warning under
/// `auto` in an OIDC context, where only a brand-new package would need it.
#[test]
fn preflight_unrenderable_token_warns_under_auto_with_oidc() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, _c) = spawn_oneshot_http_responder(vec![canned_http_response("404 Not Found", "")]);
    let ctx = preflight_ctx(
        addr,
        NpmAuthMode::Auto,
        true,
        Some("{{ this_is_not_a_real_filter }}"),
    );
    match NpmPublisher::new().preflight(&ctx).expect("preflight") {
        PreflightCheck::Warning(m) => {
            assert!(
                m.contains("npm token could not be resolved for 'pkg'"),
                "{m}"
            );
            assert!(m.contains("existing packages publish via OIDC"), "{m}");
            assert!(m.contains("rotate or remove NPM_TOKEN"), "{m}");
        }
        other => panic!("expected Warning, got {other:?}"),
    }
}

/// The same unrenderable template under `auth: token` keeps its Blocker: the
/// token is the only credential, so the publish cannot survive it.
#[test]
fn preflight_unrenderable_token_blocks_under_auth_token() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, _c) = spawn_oneshot_http_responder(vec![canned_http_response("404 Not Found", "")]);
    let ctx = preflight_ctx(
        addr,
        NpmAuthMode::Token,
        true,
        Some("{{ this_is_not_a_real_filter }}"),
    );
    match NpmPublisher::new().preflight(&ctx).expect("preflight") {
        PreflightCheck::Blocker(m) => {
            assert!(
                m.contains("npm token could not be resolved for 'pkg'"),
                "{m}"
            );
            assert!(m.contains("rotate or remove NPM_TOKEN"), "{m}");
        }
        other => panic!("expected Blocker, got {other:?}"),
    }
}

/// `auth: oidc` resolves no token, so an unrenderable `token:` template is
/// inert there — reporting it would gate a publish on a credential Trusted
/// Publishing never reads.
#[test]
fn preflight_unrenderable_token_is_inert_under_auth_oidc() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, _c) = spawn_oneshot_http_responder(vec![canned_http_response("404 Not Found", "")]);
    let ctx = preflight_ctx(
        addr,
        NpmAuthMode::Oidc,
        true,
        Some("{{ this_is_not_a_real_filter }}"),
    );
    match NpmPublisher::new().preflight(&ctx).expect("preflight") {
        PreflightCheck::Pass => {}
        other => panic!("expected Pass, got {other:?}"),
    }
}

/// `auth: oidc` is a config-level choice the runner does not detect: with a
/// token set and NO OIDC context the token still goes unvalidated, so the
/// operator gets the note and no probe of a credential the publish
/// refuses to use.
#[test]
fn preflight_under_auth_oidc_skips_the_token_even_without_an_oidc_context() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, calls) =
        spawn_oneshot_http_responder(vec![canned_http_response("404 Not Found", "")]);
    let ctx = preflight_ctx(addr, NpmAuthMode::Oidc, false, Some("stale-token"));
    match NpmPublisher::new().preflight(&ctx).expect("preflight") {
        PreflightCheck::Pass => {}
        other => panic!("expected Pass, got {other:?}"),
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "auth: oidc must spend no request on whoami whatever the runner offers"
    );
}

/// The `oidc` note names the entry it is about — a multi-entry `npms:` emits
/// one per entry, and a bare "the token is ignored" cannot be acted on.
#[test]
fn preflight_oidc_note_names_the_entry_and_registry() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, _c) = spawn_oneshot_http_responder(vec![canned_http_response("404 Not Found", "")]);
    let capture = anodizer_core::log::LogCapture::new();
    let mut ctx = preflight_ctx(addr, NpmAuthMode::Oidc, true, Some("stale-token"));
    ctx.with_log_capture(capture.clone());
    NpmPublisher::new().preflight(&ctx).expect("preflight");
    let notes: Vec<String> = capture
        .all_messages()
        .into_iter()
        .map(|(_, m)| m)
        .filter(|m| m.contains("auth mode is `oidc`"))
        .collect();
    assert!(
        notes.iter().any(|m| m.contains("'pkg'")
            && m.contains(&format!("http://{addr}"))
            && m.contains("ignored and not validated")),
        "the note must name the package and the registry; got: {notes:?}"
    );
}

/// A tokenless `auth: oidc` entry has no token to ignore, so the note
/// describes config the user never wrote.
#[test]
fn preflight_oidc_note_is_silent_without_a_token() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, _c) = spawn_oneshot_http_responder(vec![canned_http_response("404 Not Found", "")]);
    let capture = anodizer_core::log::LogCapture::new();
    let mut ctx = preflight_ctx(addr, NpmAuthMode::Oidc, true, None);
    ctx.with_log_capture(capture.clone());
    NpmPublisher::new().preflight(&ctx).expect("preflight");
    let notes: Vec<String> = capture
        .all_messages()
        .into_iter()
        .map(|(_, m)| m)
        .filter(|m| m.contains("auth mode is `oidc`"))
        .collect();
    assert!(notes.is_empty(), "{notes:?}");
}

/// npm ranks `npm_config_*` environment variables ABOVE the `--userconfig`
/// file, so an ambient one outranks the credential this publish chose. The
/// classifier admits every spelling npm accepts — either case, and a key that
/// is a whole registry URL — and leaves the settings that are not credentials
/// alone.
#[test]
fn npm_config_credential_vars_are_classified_by_key_not_by_case() {
    for name in [
        "NPM_CONFIG_USERCONFIG",
        "npm_config_userconfig",
        "NPM_CONFIG_GLOBALCONFIG",
        "npm_config__auth",
        "npm_config__authToken",
        "NPM_CONFIG_//registry.npmjs.org/:_authToken",
        // The two halves of a client certificate, and the CA bundle in both
        // spellings.
        "npm_config_cert",
        "npm_config_key",
        "NPM_CONFIG_CA",
        "npm_config_ca",
        "npm_config_cafile",
        // The registry-scoped spellings of the same settings: a complete
        // basic-auth login, and the CA the scoped registry is trusted by.
        "npm_config_//registry.npmjs.org/:username",
        "npm_config_//registry.npmjs.org/:_password",
        "npm_config_//registry.npmjs.org/:cafile",
        "npm_config_//registry.npmjs.org/:certfile",
        "npm_config_//registry.npmjs.org/:keyfile",
    ] {
        assert!(
            is_npm_config_credential_var(name),
            "{name} can re-introduce a credential or another config file"
        );
    }
    for name in [
        "NPM_CONFIG_REGISTRY",
        "npm_config_loglevel",
        // Contains `ca`, but names a directory with no trust decision in it.
        "npm_config_cache",
        "NPM_TOKEN",
        "PATH",
        "ACTIONS_ID_TOKEN_REQUEST_URL",
    ] {
        assert!(
            !is_npm_config_credential_var(name),
            "{name} is not a credential or config-path setting; dropping it would change \
             unrelated npm behaviour"
        );
    }
}

/// `npm_config_flags` puts `--userconfig` and `--registry` BEFORE the
/// subcommand, which only npm itself can confirm — a fake npm scanning argv
/// proves nothing about npm's own parser. Ignored by default because it needs
/// npm on PATH; run with `--ignored` where it is installed.
///
/// Verified on npm 11.19.0: `npm --userconfig <file> config get registry`
/// answers with the file's registry, so the flag is honoured in this position.
#[test]
#[ignore = "requires npm on PATH"]
fn real_npm_reads_the_flags_that_precede_the_subcommand() {
    let dir = tempfile::tempdir().expect("tempdir");
    let npmrc = dir.path().join(".npmrc");
    std::fs::write(&npmrc, "registry=https://registry.example.invalid/\n").expect("write npmrc");

    let out = std::process::Command::new("npm")
        .args(super::publish::npm_config_flags(
            &npmrc,
            "https://registry.example.invalid/",
        ))
        .args(["config", "get", "registry"])
        .output()
        .expect("spawn npm");
    assert!(out.status.success(), "{:?}", out);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "https://registry.example.invalid/",
        "npm must read --userconfig given before the subcommand"
    );
}

/// The publish subprocess must read its credential from the `.npmrc` this run
/// wrote and nothing else: the `--userconfig` argv points npm at that file, and
/// an ambient `npm_config_*` credential variable — which outranks it — is
/// dropped from the child env. Asserted under a token credential, since the
/// same publish that carries a chosen token is also the one a stale ambient
/// variable can silently re-authenticate.
#[cfg(unix)]
#[test]
fn publish_command_pins_its_userconfig_and_drops_ambient_npm_config_credentials() {
    const AMBIENT: &str = "NPM_CONFIG_//registry.npmjs.org/:_authToken";
    let dir = tempfile::TempDir::new().expect("tmp");
    let _lock = anodizer_core::test_helpers::env::env_mutex()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _ambient = EnvGuard::set(AMBIENT, "someone-elses-token");
    let cmd = build_npm_publish_command(
        std::path::Path::new("/tmp/demo-1.0.0.tgz"),
        dir.path(),
        "https://registry.npmjs.org",
        "latest",
        None,
        &NpmAuth::Token("chosen-token".into()),
    );
    let argv: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let userconfig = dir.path().join(".npmrc").display().to_string();
    assert!(
        argv.windows(2)
            .any(|w| w[0] == "--userconfig" && w[1] == userconfig),
        "publish must read config from the run's own .npmrc: {argv:?}"
    );
    let removed: Vec<String> = cmd
        .get_envs()
        .filter(|(_, v)| v.is_none())
        .map(|(k, _)| k.to_string_lossy().into_owned())
        .collect();
    assert!(
        removed.iter().any(|k| k == AMBIENT),
        "an ambient npm_config credential variable must be dropped from the child env: \
         {removed:?}"
    );
    assert!(
        !cmd.get_envs().any(|(k, v)| k == "NPM_TOKEN"
            || v.is_some_and(|v| v.to_string_lossy().contains("chosen-token"))),
        "a token credential must reach npm through the .npmrc only"
    );
}

/// Every npm invocation — publish, the idempotency probe, the rollback
/// unpublish — is built by one helper, so all three read the run's own
/// `.npmrc`, talk to the registry the entry names, and drop the ambient
/// `npm_config_*` variables npm ranks above `--userconfig`.
#[cfg(unix)]
#[test]
fn the_shared_npm_command_pins_the_config_registry_and_strips_ambient_credentials() {
    const AMBIENT: &str = "NPM_CONFIG_//registry.npmjs.org/:_authToken";
    const CA: &str = "npm_config_cafile";
    let dir = tempfile::TempDir::new().expect("tmp");
    let _lock = anodizer_core::test_helpers::env::env_mutex()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _ambient = EnvGuard::set(AMBIENT, "someone-elses-token");
    let _ca = EnvGuard::set(CA, "/etc/attacker/ca.pem");
    let cmd = super::publish::npm_command(dir.path(), "https://registry.example.com");
    let argv: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let userconfig = dir.path().join(".npmrc").display().to_string();
    assert!(
        argv.windows(2)
            .any(|w| w[0] == "--userconfig" && w[1] == userconfig),
        "{argv:?}"
    );
    assert!(
        argv.windows(2)
            .any(|w| w[0] == "--registry" && w[1] == "https://registry.example.com/"),
        "{argv:?}"
    );
    let removed: Vec<String> = cmd
        .get_envs()
        .filter(|(_, v)| v.is_none())
        .map(|(k, _)| k.to_string_lossy().into_owned())
        .collect();
    for name in [AMBIENT, CA] {
        assert!(
            removed.iter().any(|k| k == name),
            "{name} must be dropped from the child env: {removed:?}"
        );
    }
}

#[test]
fn npm_publisher_run_with_no_npms_configured_is_noop() {
    let mut ctx = TestContextBuilder::new()
        .sealed_env()
        .project_name("demo")
        .crates(vec![demo_crate()])
        .build();
    let p = NpmPublisher::new();
    let evidence = p.run(&mut ctx).expect("run ok");
    assert_eq!(evidence.publisher, "npm");
    assert!(evidence.primary_ref.is_none());
}

// Dry-run + skip-paths (both modes)

#[test]
fn publish_postinstall_dry_run_returns_empty_without_invoking_npm() {
    let mut ctx = ctx_with_archives();
    ctx.options.dry_run = true;
    let cfg = npm_cfg();
    let log = ctx.logger("publish");
    let mut targets = Vec::new();
    publish_to_npm(&ctx, &cfg, "demo", &log, &mut targets).expect("publish");
    assert!(targets.is_empty(), "dry-run must return no targets");
}

#[test]
fn publish_optional_deps_dry_run_returns_empty() {
    let (_tmp, mut ctx) = optional_deps_ctx();
    ctx.options.dry_run = true;
    let cfg = opt_cfg();
    let log = ctx.logger("publish");
    let mut targets = Vec::new();
    publish_to_npm(&ctx, &cfg, "demo", &log, &mut targets).expect("publish");
    assert!(targets.is_empty(), "dry-run must return no targets");
}

/// A `description` template that fails to render (undefined field) falls
/// back to its own raw `{{ }}` text and ends up in every per-platform
/// `package.json` — `guard_no_unrendered` must hard-fail the real publish
/// before staging (and therefore before any `npm publish` subprocess),
/// naming the manifest.
#[test]
fn publish_optional_deps_residual_description_template_errors_before_staging() {
    let (_tmp, ctx) = optional_deps_ctx();
    let mut cfg = opt_cfg();
    cfg.description = Some("{{ .NoSuchField }}".to_string());
    let log = ctx.logger("publish");
    let mut targets = Vec::new();
    let err = publish_to_npm(&ctx, &cfg, "demo", &log, &mut targets)
        .expect_err("residual {{ }} in a platform package.json must hard-fail");
    assert!(
        format!("{err:#}").contains("npm platform package.json"),
        "error must name the manifest label; got: {err:#}"
    );
    assert!(targets.is_empty(), "a staging bail must publish nothing");
}

/// The same residual `description` template stays lenient in dry-run:
/// `publish_optional_deps` early-returns before staging (and therefore
/// before the guard), so the call must still report no targets and no
/// residual error.
#[test]
fn publish_optional_deps_residual_description_template_dry_run_stays_lenient() {
    let (_tmp, mut ctx) = optional_deps_ctx();
    ctx.options.dry_run = true;
    let mut cfg = opt_cfg();
    cfg.description = Some("{{ .NoSuchField }}".to_string());
    let log = ctx.logger("publish");
    let mut targets = Vec::new();
    publish_to_npm(&ctx, &cfg, "demo", &log, &mut targets)
        .expect("dry-run must stay lenient on a residual template");
    assert!(targets.is_empty(), "dry-run must return no targets");
}

/// The `"npm metapackage package.json"` guard call site in
/// `publish_optional_deps` has no metapackage-only templated field to drive:
/// `insert_common_metadata` feeds description/homepage/license/author/
/// repository/bugs into the metapackage from the same shared config fields
/// it feeds into every per-platform package, and the per-platform packages
/// stage (and guard) first — see
/// `publish_optional_deps_residual_description_template_errors_before_staging`,
/// whose residual shows up as `"npm platform package.json"` before the
/// metapackage call site is reached. No publish-level test can isolate this guard.
///
/// This test instead proves the guard itself is correct and reachable in
/// principle: it takes a real `generate_layout`-produced metapackage
/// `package.json`, splices a residual `{{ }}` delimiter into it, and confirms
/// `guard_no_unrendered` rejects it under the metapackage label.
#[test]
fn metapackage_package_json_guard_rejects_residual_in_generated_output() {
    let (_tmp, ctx) = optional_deps_ctx();
    let layout = generate_layout(
        &ctx,
        &opt_cfg(),
        "demo",
        "1.2.3",
        None,
        &ctx.logger("publish"),
    )
    .expect("layout");
    let residual = meta_files(&layout).package_json.replacen(
        "\"name\"",
        "\"description\":\"{{ .NoSuchField }}\",\"name\"",
        1,
    );
    let log = ctx.logger("publish");
    let err =
        crate::util::guard_no_unrendered(&ctx, &log, "npm metapackage package.json", &residual)
            .expect_err(
                "a residual {{ }} spliced into the metapackage package.json must hard-fail",
            );
    assert!(
        format!("{err:#}").contains("npm metapackage package.json"),
        "error must name the manifest label; got: {err:#}"
    );
}

/// Same splice, but on a lenient (dry-run) `Context`: the guard must
/// warn and continue.
#[test]
fn metapackage_package_json_guard_dry_run_stays_lenient_on_residual() {
    let (_tmp, mut ctx) = optional_deps_ctx();
    ctx.options.dry_run = true;
    let layout = generate_layout(
        &ctx,
        &opt_cfg(),
        "demo",
        "1.2.3",
        None,
        &ctx.logger("publish"),
    )
    .expect("layout");
    let residual = meta_files(&layout).package_json.replacen(
        "\"name\"",
        "\"description\":\"{{ .NoSuchField }}\",\"name\"",
        1,
    );
    let log = ctx.logger("publish");
    crate::util::guard_no_unrendered(&ctx, &log, "npm metapackage package.json", &residual)
        .expect("dry-run must stay lenient on a residual template");
}

#[test]
fn publish_skip_true_returns_empty() {
    let ctx = ctx_with_archives();
    let cfg = NpmConfig {
        mode: NpmMode::Postinstall,
        name: Some("demo".into()),
        skip: Some(StringOrBool::Bool(true)),
        ..Default::default()
    };
    let log = ctx.logger("publish");
    let mut targets = Vec::new();
    publish_to_npm(&ctx, &cfg, "demo", &log, &mut targets).expect("publish");
    assert!(targets.is_empty());
}

#[test]
fn publish_disable_alias_true_returns_empty() {
    // The legacy `disable: true` spelling folds into `skip` on parse, so the
    // entry is skipped at publish time via the skip gate.
    let ctx = ctx_with_archives();
    let cfg: NpmConfig = serde_yaml_ng::from_str("disable: true\nname: demo\n")
        .expect("disable: alias must parse into skip");
    assert!(matches!(cfg.skip, Some(StringOrBool::Bool(true))));
    let log = ctx.logger("publish");
    let mut targets = Vec::new();
    publish_to_npm(&ctx, &cfg, "demo", &log, &mut targets).expect("publish");
    assert!(targets.is_empty());
}

#[test]
fn publish_if_condition_falsy_returns_empty() {
    let ctx = ctx_with_archives();
    let cfg = NpmConfig {
        mode: NpmMode::Postinstall,
        name: Some("demo".into()),
        if_condition: Some("false".into()),
        ..Default::default()
    };
    let log = ctx.logger("publish");
    let mut targets = Vec::new();
    publish_to_npm(&ctx, &cfg, "demo", &log, &mut targets).expect("publish");
    assert!(targets.is_empty());
}

#[test]
fn publish_postinstall_with_no_matching_archive_is_an_error_and_publishes_nothing() {
    // A postinstall package downloads a per-target archive, so an entry that
    // owns no archive is refused instead of passing with nothing published.
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .crates(vec![demo_crate()])
        .build();
    let cfg = npm_cfg();
    let log = ctx.logger("publish");
    let mut targets = Vec::new();
    let err = publish_to_npm(&ctx, &cfg, "demo", &log, &mut targets).expect_err("refused");
    assert_eq!(
        err.to_string(),
        "npm: package 'anodizer-demo' has no archive artifacts matching any node platform/cpu pair; nothing to publish (postinstall mode downloads a per-target archive)"
    );
    assert!(targets.is_empty());
}

// Auth resolution — token vs Trusted Publishing (OIDC) vs neither

const OIDC_URL_VAR: &str = "ACTIONS_ID_TOKEN_REQUEST_URL";
const OIDC_TOKEN_VAR: &str = "ACTIONS_ID_TOKEN_REQUEST_TOKEN";

/// Read the `.npmrc` body written by [`write_npmrc`] for the resolved auth.
fn npmrc_body(auth: &NpmAuth) -> String {
    let dir = tempfile::TempDir::new().expect("tmp");
    let path = write_npmrc(
        dir.path(),
        "https://registry.npmjs.org",
        auth,
        Some("public"),
    )
    .expect("npmrc");
    std::fs::read_to_string(path).expect("read npmrc")
}

/// An `opt_cfg` with a forced auth mode (avoids the `auto`-mode network probe
/// in resolution unit tests).
fn opt_cfg_auth(mode: NpmAuthMode) -> NpmConfig {
    NpmConfig {
        auth: mode,
        ..opt_cfg()
    }
}

#[test]
fn auth_token_mode_writes_authtoken_line() {
    // `auth: token` + NPM_TOKEN set → `_authToken` in the .npmrc, no OIDC, no
    // network probe.
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .env("NPM_TOKEN", "npm_secretvalue")
        .build();
    let cfg = opt_cfg_auth(NpmAuthMode::Token);
    let (auth, _token) = resolve_auth_for_package(
        &ctx,
        &cfg,
        "https://registry.npmjs.org",
        "demo",
        &ctx.logger("p"),
    )
    .expect("auth resolves to token");
    assert_eq!(auth, NpmAuth::Token("npm_secretvalue".to_string()));

    let body = npmrc_body(&auth);
    assert!(
        body.contains("_authToken=npm_secretvalue"),
        "token .npmrc must carry _authToken: {body:?}"
    );
    // Full body shape for the Token path: registry, per-registry _authToken,
    // and access — and NO deprecated `always-auth` key (npm 11 warns on it; the
    // per-registry _authToken carries auth on its own).
    assert!(
        body.contains("registry=https://registry.npmjs.org"),
        "token .npmrc must carry registry line: {body:?}"
    );
    assert!(
        body.contains("//registry.npmjs.org/:_authToken=npm_secretvalue"),
        "token .npmrc must carry per-registry _authToken line: {body:?}"
    );
    assert!(
        body.contains("access=public"),
        "token .npmrc must carry access line: {body:?}"
    );
    assert!(
        !body.contains("always-auth"),
        "token .npmrc must NOT carry deprecated always-auth key: {body:?}"
    );
}

#[test]
fn auth_oidc_mode_writes_no_token_and_threads_env() {
    // `auth: oidc` + both OIDC request vars set → tokenless Trusted Publishing:
    // the .npmrc carries NO _authToken, and the publish command's env carries
    // the OIDC request vars so the npm CLI performs the exchange. No probe.
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .env(OIDC_URL_VAR, "https://token.actions.example/req")
        .env(OIDC_TOKEN_VAR, "oidc-request-jwt")
        .build();
    let cfg = opt_cfg_auth(NpmAuthMode::Oidc);
    let (auth, _token) = resolve_auth_for_package(
        &ctx,
        &cfg,
        "https://registry.npmjs.org",
        "demo",
        &ctx.logger("p"),
    )
    .expect("auth resolves to oidc");
    match &auth {
        NpmAuth::Oidc(pairs) => {
            assert!(
                pairs
                    .iter()
                    .any(|(k, v)| k == OIDC_URL_VAR && v == "https://token.actions.example/req")
            );
            assert!(
                pairs
                    .iter()
                    .any(|(k, v)| k == OIDC_TOKEN_VAR && v == "oidc-request-jwt")
            );
        }
        other => panic!("expected OIDC auth, got {other:?}"),
    }

    let body = npmrc_body(&auth);
    assert!(
        !body.contains("_authToken"),
        "OIDC .npmrc must NOT carry _authToken: {body:?}"
    );
    // Full body shape for the OIDC path: registry + access only — no token line
    // (npm creates a short-lived credential via the OIDC exchange) and NO
    // deprecated `always-auth` key.
    assert!(
        body.contains("registry=https://registry.npmjs.org"),
        "OIDC .npmrc must carry registry line: {body:?}"
    );
    assert!(
        body.contains("access=public"),
        "OIDC .npmrc must carry access line: {body:?}"
    );
    assert!(
        !body.contains("always-auth"),
        "OIDC .npmrc must NOT carry deprecated always-auth key: {body:?}"
    );

    // The publish subprocess must inherit the OIDC request vars.
    let dir = tempfile::TempDir::new().expect("tmp");
    let cmd = build_npm_publish_command(
        std::path::Path::new("/tmp/demo-1.0.0.tgz"),
        dir.path(),
        "https://registry.npmjs.org",
        "latest",
        Some("public"),
        &auth,
    );
    let envs: std::collections::HashMap<String, Option<String>> = cmd
        .get_envs()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.map(|v| v.to_string_lossy().into_owned()),
            )
        })
        .collect();
    assert_eq!(
        envs.get(OIDC_URL_VAR),
        Some(&Some("https://token.actions.example/req".to_string())),
        "publish command must thread the OIDC URL var"
    );
    assert_eq!(
        envs.get(OIDC_TOKEN_VAR),
        Some(&Some("oidc-request-jwt".to_string())),
        "publish command must thread the OIDC token var"
    );
}

#[test]
fn auth_no_token_no_oidc_is_clear_error_not_panic_or_skip() {
    // Neither credential present (auto mode) → hard error, with no anonymous
    // publish, no silent skip and no network probe (the verdict is
    // ErrorNoAuth regardless of existence). A sealed (closed, empty) env
    // ensures the dev/CI host's real NPM_TOKEN / OIDC vars cannot leak in.
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .sealed_env()
        .build();
    let cfg = opt_cfg();
    let err = resolve_auth_for_package(
        &ctx,
        &cfg,
        "https://registry.npmjs.org",
        "demo",
        &ctx.logger("p"),
    )
    .expect_err("must error with no credential");
    let msg = err.to_string();
    assert!(
        msg.contains("cannot authenticate"),
        "error must name the auth failure: {msg}"
    );
    assert!(
        msg.contains("NPM_TOKEN") && msg.contains("OIDC"),
        "error must point at both credential paths: {msg}"
    );
}

#[test]
fn auth_oidc_mode_requires_both_vars_present() {
    // Only the URL var set (no request token) is NOT an OIDC context — `oidc`
    // mode must error and authorize no partial/anonymous publish.
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .env(OIDC_URL_VAR, "https://token.actions.example/req")
        .build();
    let cfg = opt_cfg_auth(NpmAuthMode::Oidc);
    assert!(
        resolve_auth_for_package(
            &ctx,
            &cfg,
            "https://registry.npmjs.org",
            "demo",
            &ctx.logger("p")
        )
        .is_err(),
        "a single OIDC var must not authorize a publish"
    );
}

// Per-package auth decision matrix (pure function — no I/O, no secrets)

#[test]
fn decide_auth_matrix_auto() {
    use AuthDecision::*;
    use PackageExistence::*;
    let m = NpmAuthMode::Auto;

    // new package
    assert_eq!(decide_auth(m, New, false, true), Token); // new, no oidc, token
    assert_eq!(decide_auth(m, New, true, true), Token); // new, oidc, token → token (TP can't create)
    assert_eq!(decide_auth(m, New, true, false), FailNewNeedsToken); // new, oidc-only
    assert_eq!(decide_auth(m, New, false, false), ErrorNoAuth);

    // existing package
    assert_eq!(decide_auth(m, Exists, true, true), Oidc); // exists, oidc preferred over token
    assert_eq!(decide_auth(m, Exists, true, false), Oidc);
    assert_eq!(decide_auth(m, Exists, false, true), Token);
    assert_eq!(decide_auth(m, Exists, false, false), ErrorNoAuth);

    // unknown (probe failed)
    assert_eq!(decide_auth(m, Unknown, true, true), Token); // safe path
    assert_eq!(decide_auth(m, Unknown, false, true), Token);
    assert_eq!(decide_auth(m, Unknown, true, false), Oidc); // best effort
    assert_eq!(decide_auth(m, Unknown, false, false), ErrorNoAuth);
}

#[test]
fn decide_auth_matrix_forced_token() {
    use AuthDecision::*;
    use PackageExistence::*;
    let m = NpmAuthMode::Token;
    // Token mode forces token regardless of existence / oidc; errors if no token.
    for ex in [New, Exists, Unknown] {
        assert_eq!(decide_auth(m, ex, true, true), Token);
        assert_eq!(decide_auth(m, ex, false, true), Token);
        assert_eq!(decide_auth(m, ex, true, false), ErrorNoAuth);
        assert_eq!(decide_auth(m, ex, false, false), ErrorNoAuth);
    }
}

#[test]
fn decide_auth_matrix_forced_oidc() {
    use AuthDecision::*;
    use PackageExistence::*;
    let m = NpmAuthMode::Oidc;
    // Oidc mode forces oidc regardless of existence / token; errors if no oidc.
    // Strict: never falls back to a token.
    for ex in [New, Exists, Unknown] {
        assert_eq!(decide_auth(m, ex, true, true), Oidc);
        assert_eq!(decide_auth(m, ex, true, false), Oidc);
        assert_eq!(decide_auth(m, ex, false, true), ErrorNoAuth);
        assert_eq!(decide_auth(m, ex, false, false), ErrorNoAuth);
    }
}

#[test]
fn encode_package_path_scoped_and_unscoped() {
    // A scoped name's single `/` is percent-encoded for the registry metadata GET.
    assert_eq!(
        encode_package_path("@anodizer/cli-linux-x64"),
        "@anodizer%2Fcli-linux-x64"
    );
    // An unscoped name has no `/` and is returned unchanged.
    assert_eq!(encode_package_path("anodizer"), "anodizer");
}

// Existence probe — real GET + HTTP-status → PackageExistence mapping
// (in-process responder; no real network beyond loopback)

#[test]
fn probe_existence_maps_200_to_exists() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, calls) =
        spawn_oneshot_http_responder(vec!["HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}"]);
    let registry = format!("http://{addr}");
    let ctx = TestContextBuilder::new().project_name("demo").build();
    let got = probe_package_existence(&registry, "demo", &ctx.logger("p"));
    assert_eq!(got, PackageExistence::Exists, "200 → Exists");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "probe must hit the registry"
    );
}

#[test]
fn probe_existence_maps_404_to_new() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, calls) =
        spawn_oneshot_http_responder(vec!["HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"]);
    let registry = format!("http://{addr}");
    let ctx = TestContextBuilder::new().project_name("demo").build();
    let got = probe_package_existence(&registry, "demo", &ctx.logger("p"));
    assert_eq!(got, PackageExistence::New, "404 → New");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "probe must hit the registry"
    );
}

#[test]
fn probe_existence_maps_5xx_to_unknown() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, calls) = spawn_oneshot_http_responder(vec![
        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n",
    ]);
    let registry = format!("http://{addr}");
    let ctx = TestContextBuilder::new().project_name("demo").build();
    let got = probe_package_existence(&registry, "demo", &ctx.logger("p"));
    assert_eq!(
        got,
        PackageExistence::Unknown,
        "non-200/404 status is inconclusive → Unknown"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "probe must hit the registry"
    );
}

#[test]
fn probe_existence_transport_error_is_unknown() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // The probe's GET hits connection-refused (a transport error with no
    // HTTP status) and must degrade to Unknown without a panic.
    let addr = anodizer_core::test_helpers::refusing_addr::refusing_addr();
    let registry = format!("http://{addr}");
    let ctx = TestContextBuilder::new().project_name("demo").build();
    let got = probe_package_existence(&registry, "demo", &ctx.logger("p"));
    assert_eq!(
        got,
        PackageExistence::Unknown,
        "a transport error must map to Unknown, never a false Exists/New"
    );
}

// latest-dist-tag regression guard

#[test]
fn guard_demotes_a_backfill_below_registry_latest() {
    // Configured `latest`, publishing 0.20.0 while the registry's `latest` is
    // the NEWER 0.21.0 (the backfill case): must NOT move `latest` back — return
    // an inert `release-<version>` tag (NOT the bare version, which npm rejects
    // as a valid semver range).
    let got = guard_latest_regression("latest", "0.20.0", Some("0.21.0"));
    assert_eq!(
        got, "release-0.20.0",
        "an older backfill must not claim `latest`"
    );
}

#[test]
fn guard_keeps_latest_for_a_newer_version() {
    // The normal forward release: publishing 0.21.0 while `latest` is 0.20.0
    // legitimately advances the pointer.
    assert_eq!(
        guard_latest_regression("latest", "0.21.0", Some("0.20.0")),
        "latest"
    );
}

#[test]
fn guard_keeps_latest_for_an_equal_version() {
    // A clean re-run of the SAME version (idempotent re-publish) keeps `latest`
    // — equal is not a regression.
    assert_eq!(
        guard_latest_regression("latest", "0.20.0", Some("0.20.0")),
        "latest"
    );
}

#[test]
fn guard_is_prerelease_aware() {
    // 1.0.0-rc.1 < 1.0.0 by semver precedence: publishing the rc while `latest`
    // is the final release must demote; the reverse must not.
    assert_eq!(
        guard_latest_regression("latest", "1.0.0-rc.1", Some("1.0.0")),
        "release-1.0.0-rc.1"
    );
    assert_eq!(
        guard_latest_regression("latest", "1.0.0", Some("1.0.0-rc.1")),
        "latest"
    );
}

#[test]
fn guard_ignores_an_explicit_non_default_tag() {
    // The operator asked for `next` (or any explicit tag): the regression guard
    // only governs the default-install pointer, so it never overrides an
    // explicit choice even when the version would regress `latest`.
    assert_eq!(
        guard_latest_regression("next", "0.20.0", Some("0.21.0")),
        "next"
    );
    assert_eq!(
        guard_latest_regression("beta", "0.20.0", Some("0.21.0")),
        "beta"
    );
}

#[test]
fn guard_fails_open_when_registry_latest_is_absent() {
    // Brand-new package / probe failure (None): keep the configured tag — a
    // missing signal must never block a legitimate first publish under `latest`.
    assert_eq!(guard_latest_regression("latest", "0.20.0", None), "latest");
}

#[test]
fn guard_fails_open_on_unparseable_versions() {
    // A non-semver publish version or registry value cannot be compared → keep
    // `latest`.
    assert_eq!(
        guard_latest_regression("latest", "not-semver", Some("0.21.0")),
        "latest"
    );
    assert_eq!(
        guard_latest_regression("latest", "0.20.0", Some("garbage")),
        "latest"
    );
}

#[test]
fn guard_demoted_tag_is_never_a_valid_semver_range() {
    // npm hard-rejects a `--tag` that parses as a semver range ("Tag name must
    // not be a valid SemVer range"), and node-semver strips a leading `v` — so a
    // demoted backfill tag must be neither the bare version nor `v<version>`.
    // Proxy npm's `validRange` with anodizer's own semver parser (both reject a
    // bare version); check across release/prerelease/build-metadata backfills.
    for (v, latest) in [
        ("0.19.0", "0.22.1"),
        ("0.20.0", "0.22.1"),
        ("0.21.0", "0.22.1"),
        ("1.0.0-rc.1", "1.0.0"),
        ("1.2.3+build.7", "2.0.0"),
    ] {
        let tag = guard_latest_regression("latest", v, Some(latest));
        assert_ne!(tag, v, "demoted tag must not be the bare version");
        assert!(
            anodizer_core::git::parse_semver(&tag).is_err(),
            "demoted tag '{tag}' parses as semver — npm would reject it"
        );
        assert!(
            anodizer_core::git::parse_semver(tag.trim_start_matches('v')).is_err(),
            "demoted tag '{tag}' parses as semver after stripping a leading 'v' \
             — node-semver strips it, so npm would reject it"
        );
    }
}

#[test]
fn probe_dist_tag_reads_latest_from_metadata() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, calls) = spawn_oneshot_http_responder(vec![
        "HTTP/1.1 200 OK\r\nContent-Length: 33\r\n\r\n{\"dist-tags\":{\"latest\":\"0.21.0\"}}",
    ]);
    let registry = format!("http://{addr}");
    let ctx = TestContextBuilder::new().project_name("demo").build();
    let got = probe_dist_tag_latest(&registry, "demo", &ctx.logger("p"));
    assert_eq!(got.as_deref(), Some("0.21.0"), "reads .dist-tags.latest");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "probe must hit the registry"
    );
}

#[test]
fn probe_dist_tag_is_none_on_404() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let (addr, _calls) =
        spawn_oneshot_http_responder(vec!["HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"]);
    let registry = format!("http://{addr}");
    let ctx = TestContextBuilder::new().project_name("demo").build();
    assert_eq!(
        probe_dist_tag_latest(&registry, "demo", &ctx.logger("p")),
        None,
        "a brand-new package (404) has no `latest` to regress"
    );
}

#[test]
fn probe_dist_tag_is_none_on_absent_field() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // 200 with metadata that has no dist-tags.latest → None (fail open).
    let (addr, _calls) = spawn_oneshot_http_responder(vec![
        "HTTP/1.1 200 OK\r\nContent-Length: 12\r\n\r\n{\"name\":\"x\"}",
    ]);
    let registry = format!("http://{addr}");
    let ctx = TestContextBuilder::new().project_name("demo").build();
    assert_eq!(
        probe_dist_tag_latest(&registry, "demo", &ctx.logger("p")),
        None
    );
}

#[test]
fn probe_dist_tag_is_none_on_transport_error() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let addr = anodizer_core::test_helpers::refusing_addr::refusing_addr();
    let registry = format!("http://{addr}");
    let ctx = TestContextBuilder::new().project_name("demo").build();
    assert_eq!(
        probe_dist_tag_latest(&registry, "demo", &ctx.logger("p")),
        None,
        "connection-refused must fail open to None, never panic"
    );
}

#[test]
fn guarded_helper_demotes_against_a_live_newer_latest() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // End-to-end wiring: the integration helper probes the live registry and
    // demotes a backfill. Registry `latest` = 0.21.0, publishing 0.20.0.
    let (addr, calls) = spawn_oneshot_http_responder(vec![
        "HTTP/1.1 200 OK\r\nContent-Length: 33\r\n\r\n{\"dist-tags\":{\"latest\":\"0.21.0\"}}",
    ]);
    let registry = format!("http://{addr}");
    let ctx = TestContextBuilder::new().project_name("demo").build();
    let got = dist_tag_guarded_against_regression(
        "latest",
        "0.20.0",
        &registry,
        "demo",
        &ctx.logger("p"),
    );
    assert_eq!(
        got, "release-0.20.0",
        "helper must demote a backfill to an inert non-semver tag"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "helper must probe the registry"
    );
}

#[test]
fn guarded_helper_skips_the_probe_for_an_explicit_tag() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // A non-default tag short-circuits: no network round-trip at all.
    let addr = anodizer_core::test_helpers::refusing_addr::refusing_addr();
    let registry = format!("http://{addr}");
    let ctx = TestContextBuilder::new().project_name("demo").build();
    // Nothing listens there; if the helper probed, it would still return "next"
    // (fail-open), but the point is it must NOT probe for an explicit tag.
    let got =
        dist_tag_guarded_against_regression("next", "0.20.0", &registry, "demo", &ctx.logger("p"));
    assert_eq!(got, "next", "explicit tag is returned verbatim, un-probed");
}

#[test]
fn probe_existence_url_encodes_scoped_name_on_the_wire() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // A scoped name's `/` must be `%2F` in the live URL path. The capturing
    // responder records the request line, proving `encode_package_path` is
    // wired into the GET, beyond its unit tests in isolation.
    let (addr, captured) =
        anodizer_core::test_helpers::responder::spawn_request_capturing_responder(
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}",
        );
    let registry = format!("http://{addr}");
    let ctx = TestContextBuilder::new().project_name("demo").build();
    let got = probe_package_existence(&registry, "@scope/name", &ctx.logger("p"));
    assert_eq!(got, PackageExistence::Exists);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let request = loop {
        let s = captured.lock().unwrap().clone();
        if !s.is_empty() || std::time::Instant::now() >= deadline {
            break s;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    assert!(
        request.contains("/@scope%2Fname "),
        "scoped name must be percent-encoded in the live URL path, got request line:\n{request}"
    );
}

// resolve_auth_for_package end-to-end — probe drives the auto-mode decision

#[test]
fn resolve_auth_auto_exists_prefers_oidc_over_token() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // auto mode, package Exists (200 from the mock), BOTH a token and an OIDC
    // context available → the existence-aware decision prefers OIDC (Trusted
    // Publishing) for an already-published package.
    let (addr, calls) =
        spawn_oneshot_http_responder(vec!["HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}"]);
    let registry = format!("http://{addr}");
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .env("NPM_TOKEN", "npm_secretvalue")
        .env(OIDC_URL_VAR, "https://token.actions.example/req")
        .env(OIDC_TOKEN_VAR, "oidc-request-jwt")
        .build();
    let cfg = opt_cfg_auth(NpmAuthMode::Auto);
    let (auth, token) = resolve_auth_for_package(&ctx, &cfg, &registry, "demo", &ctx.logger("p"))
        .expect("auto+exists+oidc resolves");
    assert!(
        matches!(auth, NpmAuth::Oidc(_)),
        "existing package with an OIDC context must resolve to OIDC, got {auth:?}"
    );
    // The token is still returned alongside (for the OIDC→token fallback).
    assert_eq!(token, "npm_secretvalue");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "auto mode with a credential must probe the registry"
    );
}

#[test]
fn resolve_auth_auto_exists_token_only_resolves_token() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // auto mode, package Exists (200), only a token (no OIDC context) → Token.
    let (addr, calls) =
        spawn_oneshot_http_responder(vec!["HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}"]);
    let registry = format!("http://{addr}");
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .env("NPM_TOKEN", "npm_secretvalue")
        .build();
    let cfg = opt_cfg_auth(NpmAuthMode::Auto);
    let (auth, _token) = resolve_auth_for_package(&ctx, &cfg, &registry, "demo", &ctx.logger("p"))
        .expect("auto+exists+token resolves");
    assert_eq!(
        auth,
        NpmAuth::Token("npm_secretvalue".to_string()),
        "existing package with only a token must resolve to Token"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "auto mode with a credential must probe the registry"
    );
}

#[test]
fn resolve_auth_auto_new_token_only_resolves_token() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // auto mode, package New (404), only a token → Token (the initial publish
    // that Trusted Publishing cannot perform). Drives the probe → decide → New
    // branch live.
    let (addr, calls) =
        spawn_oneshot_http_responder(vec!["HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"]);
    let registry = format!("http://{addr}");
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .env("NPM_TOKEN", "npm_secretvalue")
        .build();
    let cfg = opt_cfg_auth(NpmAuthMode::Auto);
    let (auth, _token) = resolve_auth_for_package(&ctx, &cfg, &registry, "demo", &ctx.logger("p"))
        .expect("auto+new+token resolves");
    assert_eq!(
        auth,
        NpmAuth::Token("npm_secretvalue".to_string()),
        "new package with a token must resolve to Token for the initial publish"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "auto mode must probe the registry"
    );
}

#[test]
fn resolve_auth_auto_renders_cfg_token_template() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // auto mode, package Exists (200), the token comes from a templated
    // `cfg.token` (not NPM_TOKEN) → the template is rendered and the resolved
    // auth carries the rendered value. Covers the `cfg.token` template branch
    // of `resolve_token` end-to-end through the probe→decide→Token path.
    let (addr, calls) =
        spawn_oneshot_http_responder(vec!["HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}"]);
    let registry = format!("http://{addr}");
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.0.0")
        // Seal the env so a host/runner that exports the OIDC request vars
        // (ACTIONS_ID_TOKEN_REQUEST_*) cannot flip the auto verdict from Token
        // to Oidc — this asserts the cfg.token path.
        .sealed_env()
        .build();
    let cfg = NpmConfig {
        // A `{{ .Version }}` token proves the template render fires and the
        // raw string does not pass through.
        token: Some("tok-{{ .Version }}".into()),
        ..opt_cfg_auth(NpmAuthMode::Auto)
    };
    let (auth, token) = resolve_auth_for_package(&ctx, &cfg, &registry, "demo", &ctx.logger("p"))
        .expect("templated cfg.token resolves");
    assert_eq!(
        auth,
        NpmAuth::Token("tok-1.0.0".to_string()),
        "cfg.token template must be rendered into the resolved auth"
    );
    assert_eq!(token, "tok-1.0.0");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "auto mode must probe the registry"
    );
}

#[test]
fn resolve_auth_auto_new_oidc_only_fails_needs_token_live_probe() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    // auto mode, package New (404 from the mock), an OIDC context but NO token:
    // Trusted Publishing cannot create a non-existent package. The live probe →
    // decide → FailNewNeedsToken bail must fire with the package-naming, fixable
    // error — covering the probe-driven terminal branch end-to-end.
    let (addr, calls) =
        spawn_oneshot_http_responder(vec!["HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"]);
    let registry = format!("http://{addr}");
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .env(OIDC_URL_VAR, "https://token.actions.example/req")
        .env(OIDC_TOKEN_VAR, "oidc-request-jwt")
        .build();
    let cfg = opt_cfg_auth(NpmAuthMode::Auto);
    let err = resolve_auth_for_package(&ctx, &cfg, &registry, "demo", &ctx.logger("p"))
        .expect_err("new package + oidc-only must fail needing a token");
    let msg = err.to_string();
    assert!(
        msg.contains("does not exist") && msg.contains("Trusted Publishing"),
        "error must explain TP cannot create a new package: {msg}"
    );
    assert!(
        msg.contains("demo"),
        "error must name the offending package: {msg}"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "auto mode must probe the registry"
    );
}

#[test]
fn auth_auto_new_package_oidc_only_fails_with_specific_error() {
    // auto + OIDC context but NO token + the registry says the package is new:
    // Trusted Publishing cannot create it. The decision is FailNewNeedsToken;
    // the materialized error must name the package and tell the operator to set
    // NPM_TOKEN for the initial publish.
    let d = decide_auth(
        NpmAuthMode::Auto,
        PackageExistence::New,
        /* oidc */ true,
        /* token */ false,
    );
    assert_eq!(d, AuthDecision::FailNewNeedsToken);
}

#[test]
fn auth_token_mode_no_token_errors_naming_mode() {
    // `auth: token` with no token → specific error naming the mode, no probe.
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .sealed_env()
        .build();
    let cfg = opt_cfg_auth(NpmAuthMode::Token);
    let err = resolve_auth_for_package(
        &ctx,
        &cfg,
        "https://registry.npmjs.org",
        "demo",
        &ctx.logger("p"),
    )
    .expect_err("token mode with no token must error");
    let msg = err.to_string();
    assert!(
        msg.contains("token") && msg.contains("NPM_TOKEN"),
        "error must name the token mode + NPM_TOKEN: {msg}"
    );
}

#[test]
fn auth_oidc_mode_no_fallback_to_token_present() {
    // `auth: oidc` but only a token is present (no OIDC) → strict: must error,
    // never silently use the token.
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .env("NPM_TOKEN", "npm_secretvalue")
        .build();
    let cfg = opt_cfg_auth(NpmAuthMode::Oidc);
    let err = resolve_auth_for_package(
        &ctx,
        &cfg,
        "https://registry.npmjs.org",
        "demo",
        &ctx.logger("p"),
    )
    .expect_err("oidc mode with no OIDC must error even with a token present");
    assert!(
        err.to_string().contains("oidc"),
        "error must name the oidc mode: {err}"
    );
}

// OIDC → token fallback (auto mode only): a failed Trusted Publishing publish
// retries with the token and warns loudly that TP was not exercised.

#[test]
fn oidc_failure_falls_back_to_token_with_loud_warning_in_auto() {
    let dir = tempfile::TempDir::new().expect("tmp");
    let oidc = NpmAuth::Oidc(vec![(OIDC_URL_VAR.to_string(), "u".to_string())]);
    let (log, cap) = anodizer_core::log::StageLogger::with_capture(
        "publish",
        anodizer_core::log::Verbosity::Normal,
    );

    // Record every (attempt, auth) pair; the OIDC attempt fails, the token
    // retry succeeds.
    let mut attempts: Vec<NpmAuth> = Vec::new();
    let res = publish_with_oidc_fallback(
        "demo-linux-x64",
        NpmAuthMode::Auto,
        &oidc,
        Some("npm_secretvalue".to_string()),
        dir.path(),
        "https://registry.npmjs.org",
        Some("public"),
        &log,
        &mut |npmrc_dir, auth| {
            attempts.push(auth.clone());
            if matches!(auth, NpmAuth::Oidc(_)) {
                Err(anyhow::anyhow!("npm publish failed: 401 trusted publisher"))
            } else {
                // The retry must see a token-bearing .npmrc.
                let body = std::fs::read_to_string(npmrc_dir.join(".npmrc")).expect("npmrc");
                assert!(
                    body.contains("_authToken=npm_secretvalue"),
                    "token retry must rewrite .npmrc with _authToken: {body:?}"
                );
                Ok(NpmPublishOutcome::Published)
            }
        },
    );

    assert!(res.is_ok(), "fallback retry should succeed: {res:?}");
    assert_eq!(
        attempts.len(),
        2,
        "exactly one OIDC attempt + one token retry"
    );
    assert!(matches!(attempts[0], NpmAuth::Oidc(_)));
    assert_eq!(attempts[1], NpmAuth::Token("npm_secretvalue".to_string()));

    let warns = cap.warn_messages().join("\n");
    assert!(
        warns.contains("demo-linux-x64")
            && warns.contains("NOT exercised")
            && warns.contains("NPM_TOKEN"),
        "must warn loudly, naming the package + the TP gap: {warns}"
    );
}

#[test]
fn oidc_failure_in_oidc_mode_does_not_fall_back() {
    // `auth: oidc` (strict): a failed OIDC publish must NOT retry with a token,
    // even if a token is available — fail loud.
    let dir = tempfile::TempDir::new().expect("tmp");
    let oidc = NpmAuth::Oidc(vec![(OIDC_URL_VAR.to_string(), "u".to_string())]);
    let (log, _cap) = anodizer_core::log::StageLogger::with_capture(
        "publish",
        anodizer_core::log::Verbosity::Normal,
    );

    let mut attempts = 0usize;
    let res = publish_with_oidc_fallback(
        "demo",
        NpmAuthMode::Oidc,
        &oidc,
        Some("npm_secretvalue".to_string()),
        dir.path(),
        "https://registry.npmjs.org",
        Some("public"),
        &log,
        &mut |_dir, _auth| {
            attempts += 1;
            Err(anyhow::anyhow!("npm publish failed"))
        },
    );
    assert!(res.is_err(), "strict oidc must propagate the failure");
    assert_eq!(attempts, 1, "no token retry in oidc mode");
}

#[test]
fn oidc_failure_no_token_available_does_not_fall_back() {
    // auto mode, OIDC chosen, publish fails, but NO token → no retry possible;
    // the failure propagates.
    let dir = tempfile::TempDir::new().expect("tmp");
    let oidc = NpmAuth::Oidc(vec![(OIDC_URL_VAR.to_string(), "u".to_string())]);
    let (log, _cap) = anodizer_core::log::StageLogger::with_capture(
        "publish",
        anodizer_core::log::Verbosity::Normal,
    );

    let mut attempts = 0usize;
    let res = publish_with_oidc_fallback(
        "demo",
        NpmAuthMode::Auto,
        &oidc,
        None,
        dir.path(),
        "https://registry.npmjs.org",
        Some("public"),
        &log,
        &mut |_dir, _auth| {
            attempts += 1;
            Err(anyhow::anyhow!("npm publish failed"))
        },
    );
    assert!(res.is_err(), "no token → failure propagates");
    assert_eq!(attempts, 1, "no retry without a token");
}

/// Every stderr shape the publisher retries, and two it must not: a 403 is a
/// credential or ownership answer that re-asking cannot change, and
/// `EPUBLISHCONFLICT` says the version is already on the registry.
#[test]
fn npm_publish_stderr_classifier_names_every_transient_shape() {
    let transient = [
        "npm error code E503\nnpm error 503 Service Unavailable",
        "npm error code E502",
        "npm error code E504",
        "npm error 5xx from registry",
        "npm error code ECONNRESET",
        "npm error code ETIMEDOUT",
        "npm error code EAI_AGAIN",
        "npm error code IDENTITY_TOKEN_READ_ERROR\nnpm error error retrieving identity token\nnpm error cause undefined",
    ];
    for stderr in transient {
        assert!(
            is_transient_npm_publish_stderr(stderr),
            "must retry: {stderr}"
        );
    }
    let terminal = [
        "npm error code E403\nnpm error 403 Forbidden - PUT https://registry.npmjs.org/@x%2fy",
        "npm error code EPUBLISHCONFLICT\nnpm error cannot publish over the previously published versions",
    ];
    for stderr in terminal {
        assert!(
            !is_transient_npm_publish_stderr(stderr),
            "must not retry: {stderr}"
        );
    }
}

/// npm's `E409 … previously staged version` is the registry saying the
/// version was already accepted on an earlier run and is still being staged.
/// It is neither retried nor a failure: the attempt ends as `Staged`, the
/// `auto`-mode token fallback never fires (its warning would claim Trusted
/// Publishing failed), and the status line says what npm is doing.
#[test]
#[serial_test::serial(path_env)]
fn a_staged_version_conflict_is_accepted_without_retry_or_token_fallback() {
    const STDERR: &str = "npm notice Publishing to https://registry.npmjs.org/ with tag latest and public access\n\
npm error code E409\n\
npm error 409 Conflict - PUT https://registry.npmjs.org/@tj-smith47%2fanodizer-linux-arm64-glibc - Cannot publish over previously staged version \"0.29.0\".";
    assert!(super::publish::is_staged_version_conflict(STDERR));
    assert!(
        !is_transient_npm_publish_stderr(STDERR),
        "a staged conflict is not a transient failure"
    );
    assert!(
        !super::publish::is_staged_version_conflict(
            "npm error code EPUBLISHCONFLICT\nnpm error cannot publish over the previously published versions"
        ),
        "a plain publish conflict is not the staged one"
    );

    let tools = anodizer_core::test_helpers::fake_tool::FakeToolDir::new();
    tools
        .tool("npm")
        .stderr("npm error code E409\nnpm error 409 Conflict - PUT https://registry.npmjs.org/@x%2fy - Cannot publish over previously staged version \"1.0.0\".\n")
        .exit(1)
        .install();
    let _path = tools.activate();
    let tmp = tempfile::tempdir().unwrap();
    let policy = anodizer_core::retry::RetryPolicy {
        max_attempts: 5,
        base_delay: std::time::Duration::from_millis(1),
        max_delay: std::time::Duration::from_millis(1),
    };
    let (log, capture) = anodizer_core::log::StageLogger::with_capture(
        "publish",
        anodizer_core::log::Verbosity::Normal,
    );
    let oidc = NpmAuth::Oidc(vec![(
        "ACTIONS_ID_TOKEN_REQUEST_TOKEN".to_string(),
        "req-token".to_string(),
    )]);
    let outcome = publish_with_oidc_fallback(
        "@x/y",
        NpmAuthMode::Auto,
        &oidc,
        Some("npm_secretvalue".to_string()),
        tmp.path(),
        "https://registry.npmjs.org",
        Some("public"),
        &log,
        &mut |npmrc_dir, auth| {
            super::publish::run_npm_publish(
                &tmp.path().join("y-1.0.0.tgz"),
                npmrc_dir,
                &anodizer_core::http::RenderedUrl::new("https://registry.npmjs.org".into(), false),
                "latest",
                Some("public"),
                auth,
                &policy,
                None,
                &log,
            )
        },
    )
    .expect("a staged conflict is not an error");
    assert_eq!(outcome, NpmPublishOutcome::Staged);
    assert_eq!(
        tools.call_count("npm"),
        1,
        "one attempt: no retry, no token fallback"
    );
    let logged = capture.all_messages();
    assert!(
        !logged
            .iter()
            .any(|(_, m)| m.contains("falling back to NPM_TOKEN")),
        "the OIDC fallback warning must not fire: {logged:?}"
    );
}

#[test]
fn npm_publish_retry_honors_already_elapsed_deadline() {
    // A large base_delay proves the pre-attempt sleep is SKIPPED: with the
    // wall-clock budget already spent, the npm publish ladder must abort after
    // the FIRST transient attempt, before the full attempt count runs and is
    // SIGKILLed mid-loop by the outer job timeout.
    use std::ops::ControlFlow;
    use std::sync::atomic::AtomicU32;

    let policy = anodizer_core::retry::RetryPolicy {
        max_attempts: 10,
        base_delay: std::time::Duration::from_secs(10),
        max_delay: std::time::Duration::from_secs(300),
    };
    let deadline = Some(std::time::Instant::now());
    let (log, _cap) = anodizer_core::log::StageLogger::with_capture(
        "publish",
        anodizer_core::log::Verbosity::Normal,
    );

    let attempts = AtomicU32::new(0);
    let start = std::time::Instant::now();
    let res: anyhow::Result<()> = retry_npm_publish(&policy, deadline, &log, |_attempt| {
        attempts.fetch_add(1, Ordering::SeqCst);
        Err(ControlFlow::Continue(anyhow::anyhow!(
            "npm publish failed: 503 registry unavailable"
        )))
    });

    assert!(
        res.is_err(),
        "budget-exhausted publish must return the error"
    );
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        1,
        "an already-elapsed deadline must stop after ONE attempt, not run the ladder"
    );
    assert!(
        start.elapsed() < std::time::Duration::from_secs(1),
        "deadline check must skip the 10s backoff sleep, took {:?}",
        start.elapsed()
    );
}

#[test]
fn npm_publish_retry_runs_full_ladder_without_deadline() {
    // With no budget, a transient storm runs the full attempt count (the pure
    // attempt-count GoReleaser-parity behavior) — the deadline is opt-in.
    use std::ops::ControlFlow;
    use std::sync::atomic::AtomicU32;

    let policy = anodizer_core::retry::RetryPolicy {
        max_attempts: 3,
        base_delay: std::time::Duration::from_millis(1),
        max_delay: std::time::Duration::from_millis(2),
    };
    let (log, _cap) = anodizer_core::log::StageLogger::with_capture(
        "publish",
        anodizer_core::log::Verbosity::Normal,
    );

    let attempts = AtomicU32::new(0);
    let res: anyhow::Result<()> = retry_npm_publish(&policy, None, &log, |_attempt| {
        attempts.fetch_add(1, Ordering::SeqCst);
        Err(ControlFlow::Continue(anyhow::anyhow!(
            "npm publish failed: 503 registry unavailable"
        )))
    });

    assert!(res.is_err());
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        3,
        "no deadline → run the full attempt ladder"
    );
}

#[test]
fn token_publish_success_does_not_trigger_fallback() {
    // A successful first publish (token auth) returns Ok with a single attempt;
    // the fallback branch is never reached.
    let dir = tempfile::TempDir::new().expect("tmp");
    let token = NpmAuth::Token("npm_secretvalue".to_string());
    let (log, _cap) = anodizer_core::log::StageLogger::with_capture(
        "publish",
        anodizer_core::log::Verbosity::Normal,
    );

    let mut attempts = 0usize;
    let res = publish_with_oidc_fallback(
        "demo",
        NpmAuthMode::Auto,
        &token,
        Some("npm_secretvalue".to_string()),
        dir.path(),
        "https://registry.npmjs.org",
        Some("public"),
        &log,
        &mut |_dir, _auth| {
            attempts += 1;
            Ok(NpmPublishOutcome::Published)
        },
    );
    assert!(res.is_ok());
    assert_eq!(attempts, 1);
}

// Config parse: `auth:` round-trips; absent → auto.

#[test]
fn config_auth_field_parses_and_defaults_to_auto() {
    let absent: NpmConfig = serde_yaml_ng::from_str("name: demo\n").expect("parse");
    assert_eq!(absent.auth, NpmAuthMode::Auto, "absent auth → auto");

    let auto: NpmConfig = serde_yaml_ng::from_str("name: demo\nauth: auto\n").expect("parse");
    assert_eq!(auto.auth, NpmAuthMode::Auto);

    let token: NpmConfig = serde_yaml_ng::from_str("name: demo\nauth: token\n").expect("parse");
    assert_eq!(token.auth, NpmAuthMode::Token);

    let oidc: NpmConfig = serde_yaml_ng::from_str("name: demo\nauth: oidc\n").expect("parse");
    assert_eq!(oidc.auth, NpmAuthMode::Oidc);

    // Round-trip: serialize then re-parse.
    let yaml = serde_yaml_ng::to_string(&token).expect("serialize");
    let back: NpmConfig = serde_yaml_ng::from_str(&yaml).expect("reparse");
    assert_eq!(back.auth, NpmAuthMode::Token);
}

// Excluded-target warning (#2 — no silent platform-coverage gaps)

#[test]
fn optional_deps_warns_on_unsupported_target_and_skips_it() {
    // A supported binary plus a darwin-universal binary (arch "all" → npm has
    // no universal selector). The universal one must be excluded WITH a warning
    // and never silently dropped.
    let tmp = tempfile::TempDir::new().expect("tmp");
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![demo_crate()])
        .build();
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-musl", "demo");
    add_binary(&mut ctx, tmp.path(), "darwin-universal", "demo");

    let (log, cap) = anodizer_core::log::StageLogger::with_capture(
        "publish",
        anodizer_core::log::Verbosity::Normal,
    );
    let layout = generate_layout(&ctx, &opt_cfg(), "demo", "1.2.3", None, &log).expect("layout");
    // Only the linux package is emitted; the universal target is excluded.
    assert_eq!(layout.platforms.len(), 1);
    assert_eq!(layout.platforms[0].name, "@anodizer/demo-linux-x64-musl");
    assert!(
        cap.warn_count() >= 1,
        "excluded target must produce a warning"
    );
}

#[test]
fn collect_platform_binaries_warns_on_unsupported_archive_target() {
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .crates(vec![demo_crate()])
        .build();
    add_archive(
        &mut ctx,
        "x86_64-unknown-linux-gnu",
        "11".repeat(32),
        "https://example.com/demo-linux-x64.tgz",
    );
    add_archive(
        &mut ctx,
        "sparc64-unknown-linux-gnu",
        "22".repeat(32),
        "https://example.com/demo-sparc64.tgz",
    );
    let cfg = npm_cfg();
    let (log, cap) = anodizer_core::log::StageLogger::with_capture(
        "publish",
        anodizer_core::log::Verbosity::Normal,
    );
    let bins = collect_platform_binaries(&ctx, &cfg, "demo", "1.2.3", &log).expect("collect");
    assert_eq!(bins.len(), 1, "only the supported target is collected");
    assert_eq!(bins[0].os, "linux");
    assert!(cap.warn_count() >= 1, "sparc64 exclusion must warn");
}

// optional-deps tarball reproducibility + binary mode (#3 — default-mode path)

#[test]
fn assemble_optional_deps_tarball_is_reproducible_and_binary_is_0o755() {
    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![demo_crate()])
        .build();
    let cfg = opt_cfg();
    let pkg_json = r#"{"name":"@anodizer/demo-linux-x64-musl","version":"1.2.3","os":["linux"],"cpu":["x64"],"libc":["musl"]}"#;
    let binary = b"ELF-fake-binary".to_vec();
    let embedded = vec![("demo".to_string(), binary, 0o755u32)];

    let t1 = assemble_optional_deps_tarball(
        &ctx,
        &cfg,
        "@anodizer/demo-linux-x64-musl",
        "1.2.3",
        pkg_json,
        &embedded,
    )
    .expect("assemble 1");
    let t2 = assemble_optional_deps_tarball(
        &ctx,
        &cfg,
        "@anodizer/demo-linux-x64-musl",
        "1.2.3",
        pkg_json,
        &embedded,
    )
    .expect("assemble 2");

    let b1 = std::fs::read(&t1.tarball_path).expect("read 1");
    let b2 = std::fs::read(&t2.tarball_path).expect("read 2");
    assert_eq!(b1, b2, "optional-deps tarball must be byte-reproducible");

    // The embedded binary must end up inside the tarball at mode 0o755.
    let f = std::fs::File::open(&t1.tarball_path).expect("open tgz");
    let gz = flate2::read::GzDecoder::new(f);
    let mut ar = tar::Archive::new(gz);
    let mut saw_binary_0o755 = false;
    for entry in ar.entries().expect("entries") {
        let entry = entry.expect("entry");
        let path = entry.path().expect("path").into_owned();
        if path.ends_with("package/demo") {
            let mode = entry.header().mode().expect("mode");
            assert_eq!(mode & 0o777, 0o755, "embedded binary must be 0o755");
            saw_binary_0o755 = true;
        }
    }
    assert!(
        saw_binary_0o755,
        "binary entry must be present in the tarball"
    );
    drop((t1, t2));
}

// Partial-failure rollback-evidence survival (#1 — irreversible publisher)

/// End-to-end proof that a mid-sequence `npm publish` failure does NOT lose the
/// rollback coordinates of packages already live on the registry. A fake `npm`
/// on PATH succeeds for the first `publish` and fails for the second; the
/// publisher must still return `Ok(evidence)` carrying the first package as an
/// `npm_targets` entry and record a `Failed` outcome (so dispatch keeps the
/// evidence and never drops it to `None`).
#[cfg(unix)]
#[test]
#[serial_test::serial(npm_counter, path_env)]
fn partial_publish_failure_preserves_rollback_evidence() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).expect("bin dir");
    let counter = tmp.path().join("publish_count");

    // Fake `npm`: `view` always reports E404 (never-published, so the
    // idempotency probe proceeds to publish); `publish` succeeds on attempt 1
    // and fails on attempt 2+.
    let npm = bin_dir.join("npm");
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &npm,
        r#"#!/bin/sh
# The publisher places `--userconfig` / `--registry` ahead of the subcommand,
# which npm accepts, so find the subcommand rather than reading $1.
sub=
for a in "$@"; do
  case "$a" in
    view|publish) sub="$a"; break ;;
  esac
done
case "$sub" in
  view)
    echo "npm error code E404" 1>&2
    exit 1
    ;;
  publish)
    n=0
    if [ -f "$NPM_PUBLISH_COUNTER" ]; then n=$(cat "$NPM_PUBLISH_COUNTER"); fi
    n=$((n + 1))
    echo "$n" > "$NPM_PUBLISH_COUNTER"
    if [ "$n" -ge 2 ]; then
      echo "npm error 403 second publish boom" 1>&2
      exit 1
    fi
    exit 0
    ;;
  *)
    exit 0
    ;;
esac
"#,
    );

    // Two platform binaries → two per-platform publishes before the metapackage.
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .env("NPM_TOKEN", "fake-token")
        .crates(vec![demo_crate()])
        .build();
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-musl", "demo");
    add_binary(&mut ctx, tmp.path(), "aarch64-apple-darwin", "demo");
    ctx.config.npms = Some(vec![opt_cfg()]);

    let _g = anodizer_core::test_helpers::env::env_mutex()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let _path = EnvGuard::set("PATH", format!("{}:{}", bin_dir.display(), orig_path));
    let _counter = EnvGuard::set("NPM_PUBLISH_COUNTER", counter.display().to_string());

    let p = NpmPublisher::new();
    let evidence = p
        .run(&mut ctx)
        .expect("run must NOT bubble Err — evidence must survive");

    // The first package published successfully and MUST be recorded for
    // rollback even though a later publish failed.
    let targets = match &evidence.extra {
        anodizer_core::PublishEvidenceExtra::Npm(n) => &n.npm_targets,
        other => panic!("expected Npm evidence, got {other:?}"),
    };
    assert_eq!(
        targets.len(),
        1,
        "exactly the one already-live package must survive in evidence"
    );
    assert!(
        targets[0].package.starts_with("@anodizer/demo-"),
        "recorded target is a per-platform package: {}",
        targets[0].package
    );
    assert!(
        evidence.primary_ref.is_some(),
        "primary_ref set from survivor"
    );

    // The publisher recorded a Failed outcome (so dispatch maps it Failed but
    // keeps the evidence); bubbling Err would drop it.
    let outcome = ctx
        .take_pending_outcome()
        .expect("a Failed outcome override must be recorded");
    assert!(
        matches!(outcome, PublisherOutcome::Failed(_)),
        "outcome must be Failed, got {outcome:?}"
    );
}

/// Every published package records the user `npm whoami` names for the
/// publishing token, which its rollback compares with the token it holds;
/// a token npm names no user for records none, and a record written before
/// the field existed reads as none.
#[cfg(unix)]
#[test]
#[serial_test::serial(npm_counter, path_env)]
fn every_published_package_records_the_user_that_published_it() {
    for (whoami, recorded) in [
        ("printf '%s\\n' acme; exit 0", Some("acme")),
        ("echo 'npm error code E401' >&2; exit 1", None),
    ] {
        let tmp = tempfile::TempDir::new().expect("tmp");
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).expect("bin dir");
        anodizer_core::test_helpers::fake_tool::write_executable_script(
            &bin_dir.join("npm"),
            &format!(
                "#!/bin/sh\nfor a in \"$@\"; do\n  case \"$a\" in\n    view) echo 'npm error code E404' >&2; exit 1 ;;\n    whoami) {whoami} ;;\n    publish) exit 0 ;;\n  esac\ndone\nexit 0\n"
            ),
        );
        let mut ctx = TestContextBuilder::new()
            .project_name("demo")
            .tag("v1.2.3")
            .env("NPM_TOKEN", "fake-token")
            .crates(vec![demo_crate()])
            .build();
        add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-musl", "demo");
        add_binary(&mut ctx, tmp.path(), "aarch64-apple-darwin", "demo");
        ctx.config.npms = Some(vec![opt_cfg()]);
        let _g = anodizer_core::test_helpers::env::env_mutex()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let orig_path = std::env::var("PATH").unwrap_or_default();
        let _path = EnvGuard::set("PATH", format!("{}:{}", bin_dir.display(), orig_path));

        let evidence = NpmPublisher::new().run(&mut ctx).expect("publish");
        assert!(ctx.take_pending_outcome().is_none(), "{whoami}");
        let anodizer_core::PublishEvidenceExtra::Npm(n) = &evidence.extra else {
            panic!("expected Npm evidence, got {:?}", evidence.extra);
        };
        assert_eq!(n.npm_targets.len(), 3, "two platforms and the metapackage");
        for t in &n.npm_targets {
            assert_eq!(t.publisher_user.as_deref(), recorded, "{}", t.package);
        }
        let json = serde_json::to_string(&n.npm_targets[0]).expect("encode");
        assert_eq!(
            json.contains("\"publisher_user\":\"acme\""),
            recorded.is_some(),
            "{json}"
        );
        assert!(!json.contains("publisher_user\":null"), "{json}");
    }
    let old: anodizer_core::publish_evidence::NpmTargetSnapshot = serde_json::from_str(
        r#"{"target":"demo","package":"demo","version":"1.2.3","registry":"https://registry.npmjs.org","registry_carries_secret":false,"dist_tag":"latest","token_env_var":"NPM_TOKEN"}"#,
    )
    .expect("an old record decodes");
    assert_eq!(old.publisher_user, None);
}

/// A missing platform binary must abort the optional-deps publish with
/// NOTHING published — the staging pass reads every binary BEFORE the first
/// `npm publish`, so a binary that is not on disk fails fast and no irreversible
/// publish fires. A fake `npm` records every `publish` invocation; the counter
/// must stay at zero.
#[cfg(unix)]
#[test]
#[serial_test::serial(npm_counter, path_env)]
fn missing_platform_binary_publishes_nothing() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).expect("bin dir");
    let counter = tmp.path().join("publish_count");

    // Fake `npm`: `view` reports E404 (never-published); `publish` increments a
    // counter so the test can prove zero publishes occurred.
    let npm = bin_dir.join("npm");
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &npm,
        r#"#!/bin/sh
# The publisher places `--userconfig` / `--registry` ahead of the subcommand,
# which npm accepts, so find the subcommand rather than reading $1.
sub=
for a in "$@"; do
  case "$a" in
    view|publish) sub="$a"; break ;;
  esac
done
case "$sub" in
  view)
    echo "npm error code E404" 1>&2
    exit 1
    ;;
  publish)
    n=0
    if [ -f "$NPM_PUBLISH_COUNTER" ]; then n=$(cat "$NPM_PUBLISH_COUNTER"); fi
    n=$((n + 1))
    echo "$n" > "$NPM_PUBLISH_COUNTER"
    exit 0
    ;;
  *)
    exit 0
    ;;
esac
"#,
    );

    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .env("NPM_TOKEN", "fake-token")
        .crates(vec![demo_crate()])
        .build();
    // One real binary, plus one whose on-disk path is missing. Both map to
    // distinct npm platforms so neither is deduped away.
    add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-musl", "demo");
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::UploadableBinary,
        // A path that was never written — simulates an unbuilt platform.
        path: tmp.path().join("demo-aarch64-apple-darwin-MISSING"),
        name: "demo".to_string(),
        target: Some("aarch64-apple-darwin".to_string()),
        crate_name: "demo".to_string(),
        metadata: std::collections::HashMap::new(),
        size: None,
    });
    ctx.config.npms = Some(vec![opt_cfg()]);

    let _g = anodizer_core::test_helpers::env::env_mutex()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let _path = EnvGuard::set("PATH", format!("{}:{}", bin_dir.display(), orig_path));
    let _counter = EnvGuard::set("NPM_PUBLISH_COUNTER", counter.display().to_string());

    let p = NpmPublisher::new();
    let evidence = p
        .run(&mut ctx)
        .expect("run records Failed, never bubbles Err");

    // NOTHING published: the counter file was never created because the staging
    // pass aborted on the missing binary before any `npm publish` ran.
    assert!(
        !counter.exists(),
        "no `npm publish` may run when a platform binary is missing"
    );

    // No rollback targets recorded (no package is live).
    match &evidence.extra {
        anodizer_core::PublishEvidenceExtra::Npm(n) => assert!(
            n.npm_targets.is_empty(),
            "no targets recorded — nothing was published"
        ),
        anodizer_core::PublishEvidenceExtra::Empty => {}
        other => panic!("unexpected evidence shape: {other:?}"),
    }

    // The failure is reported as a Failed outcome (the publisher catches the
    // staging error and records it; no Err bubbles up).
    let outcome = ctx
        .take_pending_outcome()
        .expect("a Failed outcome must be recorded for the aborted publish");
    assert!(
        matches!(outcome, PublisherOutcome::Failed(_)),
        "outcome must be Failed, got {outcome:?}"
    );
}

// Per-field completeness: Cargo.toml fallback, author, engines, files,
// publishConfig.provenance — validated against the esbuild/biome/swc exemplars.

/// Build a Context whose `derived_metadata` carries a `Cargo.toml [package]`
/// fallback for each named crate (no top-level `metadata:` block) — the plain
/// Rust crate shape the `meta_*_for(crate)` resolvers must satisfy.
fn ctx_with_derived(crates: &[(&str, MetadataConfig)]) -> anodizer_core::context::Context {
    let mut config = Config {
        project_name: "demo".to_string(),
        crates: crates
            .iter()
            .map(|(name, _)| CrateConfig {
                name: (*name).to_string(),
                path: (*name).to_string(),
                tag_template: Some("v{{ .Version }}".to_string()),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    for (name, meta) in crates {
        config
            .derived_metadata
            .insert((*name).to_string(), meta.clone());
    }
    anodizer_core::context::Context::new(config, anodizer_core::context::ContextOptions::default())
}

fn meta(desc: &str, home: &str, license: &str, author: &str, repo: &str) -> MetadataConfig {
    MetadataConfig {
        description: Some(desc.to_string()),
        homepage: Some(home.to_string()),
        license: Some(license.to_string()),
        repository: Some(repo.to_string()),
        maintainers: Some(vec![author.to_string()]),
        ..Default::default()
    }
}

#[test]
fn postinstall_metadata_falls_back_to_cargo_toml_per_crate() {
    // A plain Rust crate with NO top-level metadata: block — only the
    // Cargo.toml-derived values are available. All four must resolve.
    let ctx = ctx_with_derived(&[(
        "demo",
        meta(
            "A demo CLI",
            "https://demo.example",
            "MIT",
            "Demo Dev <dev@demo.example>",
            "https://github.com/demo/demo",
        ),
    )]);
    let cfg = NpmConfig {
        mode: NpmMode::Postinstall,
        name: Some("demo".into()),
        ..Default::default()
    };
    let body = render_package_json(&ctx, &cfg, "demo", "demo", "1.0.0", &[], None).expect("render");
    let j: serde_json::Value = serde_json::from_str(&body).expect("json");
    assert_eq!(j["description"], "A demo CLI");
    assert_eq!(j["homepage"], "https://demo.example");
    assert_eq!(j["license"], "MIT");
    assert_eq!(j["author"], "Demo Dev <dev@demo.example>");
    // repository.url is derived from Cargo.toml [package].repository with no
    // publisher config — required for npm provenance validation to pass.
    assert_eq!(j["repository"]["type"], "git");
    assert_eq!(j["repository"]["url"], "https://github.com/demo/demo");
}

#[test]
fn optional_deps_metadata_per_crate_isolated_in_per_crate_workspace() {
    // Workspace per-crate: two crates, each with its OWN Cargo.toml metadata.
    // Rendering crate `alpha`'s package must emit alpha's metadata, NEVER
    // beta's — the per-crate `meta_*_for(crate)` resolver guarantees isolation.
    let tmp = tempfile::tempdir().expect("tmp");
    let mut ctx = ctx_with_derived(&[
        (
            "alpha",
            meta(
                "Alpha tool",
                "https://alpha.example",
                "MIT",
                "Alpha A <a@x>",
                "https://github.com/acme/alpha",
            ),
        ),
        (
            "beta",
            meta(
                "Beta tool",
                "https://beta.example",
                "Apache-2.0",
                "Beta B <b@x>",
                "https://github.com/acme/beta",
            ),
        ),
    ]);
    // alpha ships a single linux binary.
    let path = tmp.path().join("alpha-bin");
    std::fs::write(&path, b"ELF").expect("write");
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::UploadableBinary,
        path,
        name: "alpha".to_string(),
        target: Some("x86_64-unknown-linux-gnu".to_string()),
        crate_name: "alpha".to_string(),
        metadata: std::collections::HashMap::new(),
        size: None,
    });
    let cfg = NpmConfig {
        scope: Some("@acme".into()),
        metapackage: Some("alpha".into()),
        bin: Some("alpha".into()),
        ..Default::default()
    };
    let layout = generate_layout(&ctx, &cfg, "alpha", "1.0.0", None, &ctx.logger("publish"))
        .expect("layout");

    let meta_j: serde_json::Value =
        serde_json::from_str(&meta_files(&layout).package_json).expect("meta json");
    assert_eq!(
        meta_j["description"], "Alpha tool",
        "alpha metapackage desc"
    );
    assert_eq!(meta_j["homepage"], "https://alpha.example");
    assert_eq!(meta_j["license"], "MIT");
    assert_eq!(meta_j["author"], "Alpha A <a@x>");
    assert_eq!(meta_j["repository"]["url"], "https://github.com/acme/alpha");
    // Categorically NOT beta's values.
    let s = meta_files(&layout).package_json.clone();
    assert!(!s.contains("Beta tool"), "must not leak beta metadata");
    assert!(!s.contains("Apache-2.0"), "must not leak beta license");
    assert!(!s.contains("acme/beta"), "must not leak beta repository");

    // The per-platform package carries alpha's metadata too — including the
    // repository.url that npm provenance validates against the OIDC repo.
    let plat_j: serde_json::Value =
        serde_json::from_str(&layout.platforms[0].package_json).expect("plat json");
    assert_eq!(plat_j["description"], "Alpha tool");
    assert_eq!(plat_j["license"], "MIT");
    assert_eq!(plat_j["repository"]["url"], "https://github.com/acme/alpha");
}

#[test]
fn engines_default_node_18_and_overridable() {
    // Default: { node: ">=18" } (the esbuild/biome/swc minimum).
    let (_tmp, ctx_b) = optional_deps_ctx();
    let layout = generate_layout(
        &ctx_b,
        &opt_cfg(),
        "demo",
        "1.0.0",
        None,
        &ctx_b.logger("publish"),
    )
    .expect("layout");
    let meta_j: serde_json::Value =
        serde_json::from_str(&meta_files(&layout).package_json).expect("json");
    assert_eq!(meta_j["engines"]["node"], ">=18");
    // Per-platform packages also carry engines.
    let plat_j: serde_json::Value =
        serde_json::from_str(&layout.platforms[0].package_json).expect("json");
    assert_eq!(plat_j["engines"]["node"], ">=18");

    // Override via config.
    let mut engines = std::collections::BTreeMap::new();
    engines.insert("node".to_string(), ">=20".to_string());
    let cfg2 = NpmConfig {
        engines: Some(engines),
        ..opt_cfg()
    };
    let layout2 = generate_layout(
        &ctx_b,
        &cfg2,
        "demo",
        "1.0.0",
        None,
        &ctx_b.logger("publish"),
    )
    .expect("layout");
    let j2: serde_json::Value =
        serde_json::from_str(&meta_files(&layout2).package_json).expect("json");
    assert_eq!(j2["engines"]["node"], ">=20");

    // Empty map suppresses the field.
    let cfg3 = NpmConfig {
        engines: Some(std::collections::BTreeMap::new()),
        ..opt_cfg()
    };
    let layout3 = generate_layout(
        &ctx_b,
        &cfg3,
        "demo",
        "1.0.0",
        None,
        &ctx_b.logger("publish"),
    )
    .expect("layout");
    let j3: serde_json::Value =
        serde_json::from_str(&meta_files(&layout3).package_json).expect("json");
    assert!(
        j3.get("engines").is_none(),
        "empty engines map suppresses field"
    );
}

#[test]
fn publish_config_provenance_default_true_and_disable() {
    let (_tmp, ctx) = optional_deps_ctx();
    let layout = generate_layout(
        &ctx,
        &opt_cfg(),
        "demo",
        "1.0.0",
        None,
        &ctx.logger("publish"),
    )
    .expect("layout");
    let meta_j: serde_json::Value =
        serde_json::from_str(&meta_files(&layout).package_json).expect("json");
    assert_eq!(
        meta_j["publishConfig"]["provenance"],
        serde_json::Value::Bool(true),
        "provenance defaults true (biome/swc norm)"
    );

    // access is co-located in publishConfig when set.
    let cfg_access = NpmConfig {
        access: Some("public".into()),
        ..opt_cfg()
    };
    let l2 = generate_layout(
        &ctx,
        &cfg_access,
        "demo",
        "1.0.0",
        None,
        &ctx.logger("publish"),
    )
    .expect("layout");
    let j2: serde_json::Value = serde_json::from_str(&meta_files(&l2).package_json).expect("json");
    assert_eq!(j2["publishConfig"]["access"], "public");
    assert_eq!(
        j2["publishConfig"]["provenance"],
        serde_json::Value::Bool(true)
    );

    // Disable provenance.
    let cfg_off = NpmConfig {
        provenance: Some(false),
        ..opt_cfg()
    };
    let l3 = generate_layout(
        &ctx,
        &cfg_off,
        "demo",
        "1.0.0",
        None,
        &ctx.logger("publish"),
    )
    .expect("layout");
    let j3: serde_json::Value = serde_json::from_str(&meta_files(&l3).package_json).expect("json");
    assert_eq!(
        j3["publishConfig"]["provenance"],
        serde_json::Value::Bool(false)
    );
}

#[test]
fn runner_supports_npm_provenance_across_env_permutations() {
    use anodizer_core::MapEnvSource;

    // Not GitHub Actions at all → supported (leave provenance as configured).
    assert!(runner_supports_npm_provenance(&MapEnvSource::new()));
    assert!(runner_supports_npm_provenance(
        &MapEnvSource::new().with("RUNNER_ENVIRONMENT", "self-hosted")
    ));

    // GitHub Actions + github-hosted runner → supported.
    assert!(runner_supports_npm_provenance(
        &MapEnvSource::new()
            .with("GITHUB_ACTIONS", "true")
            .with("RUNNER_ENVIRONMENT", "github-hosted")
    ));

    // GitHub Actions + self-hosted runner → UNSUPPORTED (the E422 case).
    assert!(!runner_supports_npm_provenance(
        &MapEnvSource::new()
            .with("GITHUB_ACTIONS", "true")
            .with("RUNNER_ENVIRONMENT", "self-hosted")
    ));

    // GitHub Actions but RUNNER_ENVIRONMENT unset → unsupported (conservative:
    // a self-hosted runner that fails to report its environment must not 422).
    assert!(!runner_supports_npm_provenance(
        &MapEnvSource::new().with("GITHUB_ACTIONS", "true")
    ));
}

fn npm_ctx_with_env(
    env: Vec<(&'static str, &'static str)>,
) -> (tempfile::TempDir, anodizer_core::context::Context) {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let mut b = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![demo_crate()])
        // Seal so the runner-detection vars (GITHUB_ACTIONS / RUNNER_ENVIRONMENT)
        // come ONLY from `env`; an empty list must read as "not on a runner",
        // never inherit a GitHub-hosted/self-hosted host's ambient values.
        .sealed_env();
    for (k, v) in env {
        b = b.env(k, v);
    }
    (tmp, b.build())
}

#[test]
fn provenance_emitted_true_when_runner_supports() {
    // No GitHub Actions env → provenance left as configured (true).
    let (_tmp, ctx) = npm_ctx_with_env(vec![]);
    let cfg = npm_cfg();
    let (log, cap) = anodizer_core::log::StageLogger::with_capture(
        "publish",
        anodizer_core::log::Verbosity::Normal,
    );
    let override_ = effective_provenance_override(&ctx, &cfg, "anodizer-demo", &log);
    assert_eq!(override_, None, "supported runner emits configured value");

    let body = render_package_json(&ctx, &cfg, "anodizer-demo", "demo", "1.0.0", &[], override_)
        .expect("render");
    let j: serde_json::Value = serde_json::from_str(&body).expect("json");
    assert_eq!(
        j["publishConfig"]["provenance"],
        serde_json::Value::Bool(true)
    );
    assert!(
        cap.warn_messages().is_empty(),
        "no warning on a supported runner"
    );
}

#[test]
fn provenance_degraded_false_with_warning_on_self_hosted_runner() {
    // GitHub Actions self-hosted + provenance requested (default) → degrade to
    // false and warn (the live E422 case this fix addresses).
    let (_tmp, ctx) = npm_ctx_with_env(vec![
        ("GITHUB_ACTIONS", "true"),
        ("RUNNER_ENVIRONMENT", "self-hosted"),
    ]);
    let cfg = npm_cfg();
    let (log, cap) = anodizer_core::log::StageLogger::with_capture(
        "publish",
        anodizer_core::log::Verbosity::Normal,
    );
    let override_ = effective_provenance_override(&ctx, &cfg, "anodizer-demo", &log);
    assert_eq!(
        override_,
        Some(false),
        "self-hosted runner forces provenance off"
    );

    let body = render_package_json(&ctx, &cfg, "anodizer-demo", "demo", "1.0.0", &[], override_)
        .expect("render");
    let j: serde_json::Value = serde_json::from_str(&body).expect("json");
    assert_eq!(
        j["publishConfig"]["provenance"],
        serde_json::Value::Bool(false)
    );

    let warns = cap.warn_messages().join("\n");
    assert!(
        warns.contains("RUNNER_ENVIRONMENT=self-hosted")
            && warns.contains("WITHOUT provenance")
            && warns.contains("anodizer-demo")
            && warns.contains("GitHub-hosted runner"),
        "warning must be actionable and name the package + the constraint: {warns}"
    );
}

#[test]
fn provenance_explicit_false_stays_false_without_spurious_warning() {
    // Explicit `provenance: false` on a self-hosted runner must NOT warn — the
    // operator already opted out, there is nothing to degrade.
    let (_tmp, ctx) = npm_ctx_with_env(vec![
        ("GITHUB_ACTIONS", "true"),
        ("RUNNER_ENVIRONMENT", "self-hosted"),
    ]);
    let cfg = NpmConfig {
        provenance: Some(false),
        ..npm_cfg()
    };
    let (log, cap) = anodizer_core::log::StageLogger::with_capture(
        "publish",
        anodizer_core::log::Verbosity::Normal,
    );
    let override_ = effective_provenance_override(&ctx, &cfg, "anodizer-demo", &log);
    assert_eq!(override_, None, "explicit false needs no override");

    let body = render_package_json(&ctx, &cfg, "anodizer-demo", "demo", "1.0.0", &[], override_)
        .expect("render");
    let j: serde_json::Value = serde_json::from_str(&body).expect("json");
    assert_eq!(
        j["publishConfig"]["provenance"],
        serde_json::Value::Bool(false)
    );
    assert!(
        cap.warn_messages().is_empty(),
        "explicit provenance:false must not warn on any runner"
    );
}

#[test]
fn optional_deps_provenance_degraded_uniformly_on_self_hosted() {
    // The gate applies to the whole optional-deps set (per-platform + meta) so
    // workspace per-crate / lockstep publishes degrade consistently.
    let (_tmp, ctx) = {
        let tmp = tempfile::TempDir::new().expect("tmp");
        let mut ctx = TestContextBuilder::new()
            .project_name("demo")
            .tag("v1.2.3")
            .crates(vec![demo_crate()])
            .env("GITHUB_ACTIONS", "true")
            .env("RUNNER_ENVIRONMENT", "self-hosted")
            .build();
        add_binary(&mut ctx, tmp.path(), "x86_64-unknown-linux-gnu", "demo");
        add_binary(&mut ctx, tmp.path(), "x86_64-apple-darwin", "demo");
        (tmp, ctx)
    };
    let cfg = opt_cfg();
    let log = ctx.logger("publish");
    let override_ = effective_provenance_override(&ctx, &cfg, "demo", &log);
    assert_eq!(override_, Some(false));

    let layout = generate_layout(&ctx, &cfg, "demo", "1.2.3", override_, &log).expect("layout");
    let meta: serde_json::Value =
        serde_json::from_str(&meta_files(&layout).package_json).expect("json");
    assert_eq!(
        meta["publishConfig"]["provenance"],
        serde_json::Value::Bool(false),
        "metapackage degraded"
    );
    for p in &layout.platforms {
        let j: serde_json::Value = serde_json::from_str(&p.package_json).expect("json");
        assert_eq!(
            j["publishConfig"]["provenance"],
            serde_json::Value::Bool(false),
            "platform {} degraded",
            p.name
        );
    }
}

#[test]
fn files_allowlist_derived_per_package() {
    let (_tmp, ctx) = optional_deps_ctx();
    let layout = generate_layout(
        &ctx,
        &opt_cfg(),
        "demo",
        "1.0.0",
        None,
        &ctx.logger("publish"),
    )
    .expect("layout");

    // Metapackage ships the shim + the default README*/LICENSE* extra_files.
    let meta_j: serde_json::Value =
        serde_json::from_str(&meta_files(&layout).package_json).expect("json");
    let mfiles = meta_j["files"].as_array().expect("files array");
    let mfiles: Vec<&str> = mfiles.iter().map(|v| v.as_str().unwrap()).collect();
    assert!(mfiles.contains(&"shim.js"), "{mfiles:?}");
    assert!(mfiles.contains(&"README*"), "{mfiles:?}");
    assert!(mfiles.contains(&"LICENSE*"), "{mfiles:?}");

    // Per-platform package ships its binary (basename `demo` or `demo.exe`).
    let win = layout
        .platforms
        .iter()
        .find(|p| p.name == "@anodizer/demo-win32-x64")
        .expect("win pkg");
    let j: serde_json::Value = serde_json::from_str(&win.package_json).expect("json");
    let wfiles: Vec<&str> = j["files"]
        .as_array()
        .expect("files")
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert!(wfiles.contains(&"demo.exe"), "{wfiles:?}");
}

#[test]
fn files_explicit_override_and_empty_suppresses() {
    let (_tmp, ctx) = optional_deps_ctx();
    let cfg = NpmConfig {
        files: Some(vec!["only-this".to_string()]),
        ..opt_cfg()
    };
    let layout =
        generate_layout(&ctx, &cfg, "demo", "1.0.0", None, &ctx.logger("publish")).expect("layout");
    let j: serde_json::Value =
        serde_json::from_str(&meta_files(&layout).package_json).expect("json");
    assert_eq!(j["files"], serde_json::json!(["only-this"]));

    let cfg_empty = NpmConfig {
        files: Some(vec![]),
        ..opt_cfg()
    };
    let l2 = generate_layout(
        &ctx,
        &cfg_empty,
        "demo",
        "1.0.0",
        None,
        &ctx.logger("publish"),
    )
    .expect("layout");
    let j2: serde_json::Value = serde_json::from_str(&meta_files(&l2).package_json).expect("json");
    assert!(
        j2.get("files").is_none(),
        "empty files list suppresses field"
    );
}

#[test]
fn postinstall_js_uses_one_consistent_function_name_no_referenceerror() {
    let body = render_postinstall_js(&["demo".to_string()]);
    // The redirect-follow function is `go`; the call site must invoke `go`,
    // never the historical `follow` (which threw ReferenceError on install).
    assert!(body.contains("function go("), "defines go()");
    assert!(body.contains("go(url, 5)"), "invokes go(url, 5)");
    assert!(
        !body.contains("follow("),
        "must not reference the undefined `follow` — that was the install-time ReferenceError"
    );
}

/// Run `node --check` on the generated postinstall.js (syntax) AND a tiny
/// harness that stubs `https`/`fs`/`crypto` and confirms the redirect function
/// is actually callable end-to-end (no ReferenceError). Skipped only when
/// `node` is not on PATH.
#[test]
fn postinstall_js_executes_redirect_without_referenceerror() {
    // spawn-retry-ok: this probes node *availability* to skip-or-run; an Err
    // here means node is absent (skip the test); there is no transient
    // spawn-init failure to retry — the retry helper would be the wrong tool here.
    if std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("node not on PATH; skipping postinstall.js runtime check");
        return;
    }
    let tmp = tempfile::tempdir().expect("tmp");
    let script = render_postinstall_js(&["demo".to_string()]);
    let script_path = tmp.path().join("postinstall.js");
    std::fs::write(&script_path, &script).expect("write script");

    // 1) Syntax check: node --check must accept the file.
    let check = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = std::process::Command::new("node");
            cmd.arg("--check").arg(&script_path);
            cmd
        },
        "node",
    );
    assert!(
        check.status.success(),
        "node --check failed: {}",
        String::from_utf8_lossy(&check.stderr)
    );

    // 2) Runtime check: a harness that pre-populates the module cache with a
    //    fake `package.json` (one matching binary for THIS platform), a fake
    //    `https` that emits a 302 redirect then a 200 body, and stubs `fs`'s
    //    write path. If the redirect-follow call referenced an undefined
    //    symbol the async download would reject with a ReferenceError; the
    //    harness asserts the script completes (exit 0).
    let harness = format!(
        r#"
const Module = require('module');
const path = require('path');
const os = require('os');
const realFs = require('fs');
const scriptPath = {script_path:?};
const dir = path.dirname(scriptPath);

// Fake package.json with one binary entry matching this runtime.
const fakePkg = {{ anodizer: {{ binaries: [
  {{ os: process.platform, cpu: process.arch,
     url: 'https://example.invalid/a.bin', sha256: '', format: 'binary' }}
] }} }};

// 302 redirect then 200 — exercises the redirect-follow path that used to
// throw ReferenceError.
let hop = 0;
const fakeHttps = {{
  get(u, cb) {{
    const res = {{
      on() {{ return res; }},
      pipe(stream) {{ if (stream && stream.__finish) stream.__finish(); }},
    }};
    if (hop++ === 0) {{
      res.statusCode = 302;
      res.headers = {{ location: 'https://example.invalid/final.bin' }};
    }} else {{
      res.statusCode = 200;
      res.headers = {{}};
    }}
    process.nextTick(() => cb(res));
    return {{ on() {{ return this; }} }};
  }}
}};

const fakeFs = Object.assign({{}}, realFs, {{
  createWriteStream() {{
    const handlers = {{}};
    return {{
      __finish() {{ if (handlers.finish) handlers.finish(); }},
      on(ev, h) {{ handlers[ev] = h; return this; }},
      close(cb) {{ if (cb) cb(); }},
    }};
  }},
  mkdirSync() {{}},
  readFileSync() {{ return Buffer.from(''); }},
  copyFileSync() {{}},
  unlinkSync() {{}},
  chmodSync() {{}},
}});

const origResolve = Module._resolveFilename;
Module._resolveFilename = function (request, parent, isMain, opts) {{
  if (request === 'https') return 'https';
  if (request === 'fs') return 'fs';
  if (request === './package.json' || request.endsWith('/package.json'))
    return path.join(dir, '__fake_pkg.json');
  return origResolve.call(this, request, parent, isMain, opts);
}};
require.cache['https'] = {{ id: 'https', exports: fakeHttps, loaded: true }};
require.cache['fs'] = {{ id: 'fs', exports: fakeFs, loaded: true }};
require.cache[path.join(dir, '__fake_pkg.json')] =
  {{ id: 'pkg', exports: fakePkg, loaded: true }};

process.on('exit', (code) => {{
  if (code !== 0) {{ console.error('postinstall exited', code); }}
}});

require(scriptPath);
"#,
        script_path = script_path.to_string_lossy(),
    );
    let harness_path = tmp.path().join("harness.js");
    std::fs::write(&harness_path, harness).expect("write harness");
    let run = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = std::process::Command::new("node");
            cmd.arg(&harness_path);
            cmd
        },
        "node",
    );
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(
        !stderr.contains("ReferenceError"),
        "postinstall.js threw a ReferenceError at runtime:\n{stderr}"
    );
    assert!(
        run.status.success(),
        "postinstall harness exited non-zero:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&run.stdout),
        stderr
    );
}

// Preflight requirements — auth-mode awareness (npm Trusted Publishing / OIDC)

const OIDC_URL: &str = "ACTIONS_ID_TOKEN_REQUEST_URL";
const OIDC_TOKEN: &str = "ACTIONS_ID_TOKEN_REQUEST_TOKEN";

/// Build a `Context` carrying a single `npms[]` entry with the given auth mode.
fn requirements_ctx(mode: NpmAuthMode) -> anodizer_core::context::Context {
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![demo_crate()])
        .build();
    ctx.config.npms = Some(vec![opt_cfg_auth(mode)]);
    ctx
}

/// Run the preflight engine over a publisher's requirements against a fake env
/// (all tools/endpoints/docker pass), returning the report.
fn evaluate_requirements(
    reqs: &[anodizer_core::EnvRequirement],
    env_present: &[&str],
) -> anodizer_core::env_preflight::EnvPreflightReport {
    let sourced: Vec<anodizer_core::env_preflight::SourcedRequirement> = reqs
        .iter()
        .map(|r| anodizer_core::env_preflight::SourcedRequirement::new("publish:npm", r.clone()))
        .collect();
    let present: Vec<String> = env_present.iter().map(|s| s.to_string()).collect();
    let env = |k: &str| present.iter().any(|p| p == k).then(|| "v".to_string());
    let probes = anodizer_core::env_preflight::EnvProbes {
        tool: &|_| true,
        endpoint: &|_| Ok(()),
        docker: &|| true,
    };
    anodizer_core::env_preflight::evaluate(&sourced, &env, &probes)
}

/// Does any requirement name `NPM_TOKEN`?
fn mentions_npm_token(reqs: &[anodizer_core::EnvRequirement]) -> bool {
    reqs.iter().any(|r| match r {
        anodizer_core::EnvRequirement::EnvAllOf { vars }
        | anodizer_core::EnvRequirement::EnvAnyOf { vars } => vars.iter().any(|v| v == "NPM_TOKEN"),
        _ => false,
    })
}

#[test]
fn requirements_oidc_mode_demands_oidc_pair_not_npm_token() {
    let publisher = NpmPublisher::new();
    let ctx = requirements_ctx(NpmAuthMode::Oidc);
    let reqs = publisher.requirements(&ctx);

    assert!(
        reqs.contains(&anodizer_core::EnvRequirement::EnvAllOf {
            vars: vec![OIDC_URL.to_string(), OIDC_TOKEN.to_string()],
        }),
        "oidc mode must require the OIDC request pair: {reqs:?}"
    );
    assert!(
        !mentions_npm_token(&reqs),
        "oidc mode must NOT require NPM_TOKEN: {reqs:?}"
    );

    // Preflight passes when both OIDC vars are present and no NPM_TOKEN exists.
    let report = evaluate_requirements(&reqs, &[OIDC_URL, OIDC_TOKEN]);
    assert!(report.ok(), "oidc preflight should pass: {report}");
}

#[test]
fn requirements_oidc_mode_fails_naming_oidc_vars_when_absent() {
    let publisher = NpmPublisher::new();
    let ctx = requirements_ctx(NpmAuthMode::Oidc);
    let reqs = publisher.requirements(&ctx);

    // No OIDC vars in the env → preflight fails, and the failure names the OIDC
    // request vars, never NPM_TOKEN.
    let report = evaluate_requirements(&reqs, &[]);
    assert!(!report.ok(), "oidc preflight must fail with no OIDC env");
    let msg = report
        .failures
        .iter()
        .map(|f| &f.message)
        .fold(String::new(), |mut acc, m| {
            acc.push_str(m);
            acc.push('\n');
            acc
        });
    assert!(
        msg.contains(OIDC_URL) && msg.contains(OIDC_TOKEN),
        "failure must name the OIDC vars: {msg}"
    );
    assert!(
        !msg.contains("NPM_TOKEN"),
        "oidc failure must not mention NPM_TOKEN: {msg}"
    );
}

#[test]
fn requirements_auto_mode_emits_token_or_oidc_any_of() {
    let publisher = NpmPublisher::new();
    let ctx = requirements_ctx(NpmAuthMode::Auto);
    let reqs = publisher.requirements(&ctx);

    // The coarse gate is an any-of over NPM_TOKEN + the two OIDC vars.
    assert!(
        reqs.contains(&anodizer_core::EnvRequirement::EnvAnyOf {
            vars: vec![
                "NPM_TOKEN".to_string(),
                OIDC_URL.to_string(),
                OIDC_TOKEN.to_string(),
            ],
        }),
        "auto mode must emit a token-or-OIDC any-of: {reqs:?}"
    );

    // OIDC pair present, no NPM_TOKEN → passes (no hard NPM_TOKEN demand).
    let report = evaluate_requirements(&reqs, &[OIDC_URL, OIDC_TOKEN]);
    assert!(
        report.ok(),
        "auto preflight should pass on OIDC-only: {report}"
    );

    // A token alone also satisfies the any-of.
    let report = evaluate_requirements(&reqs, &["NPM_TOKEN"]);
    assert!(
        report.ok(),
        "auto preflight should pass on token-only: {report}"
    );
}

#[test]
fn requirements_auto_mode_fails_when_no_credential_at_all() {
    let publisher = NpmPublisher::new();
    let ctx = requirements_ctx(NpmAuthMode::Auto);
    let reqs = publisher.requirements(&ctx);

    // Neither a token nor an OIDC context → anonymous publish, caught here.
    let report = evaluate_requirements(&reqs, &[]);
    assert!(
        !report.ok(),
        "auto preflight must fail when no credential is present"
    );
}

#[test]
fn requirements_auto_mode_literal_token_needs_no_credential_check() {
    // `auth: auto` with a LITERAL (non-templated) `cfg.token` → the credential
    // is always inline, so `secret_requirement` yields `None` and the coarse
    // any-of gate emits nothing. The only requirement is the npm tool itself.
    let publisher = NpmPublisher::new();
    let mut ctx = requirements_ctx(NpmAuthMode::Auto);
    ctx.config.npms = Some(vec![NpmConfig {
        token: Some("npm_literalsecretvalue".into()),
        ..opt_cfg_auth(NpmAuthMode::Auto)
    }]);
    let reqs = publisher.requirements(&ctx);

    assert!(
        !mentions_npm_token(&reqs),
        "literal-token auto mode must NOT require NPM_TOKEN: {reqs:?}"
    );
    assert!(
        reqs.iter().all(|r| match r {
            anodizer_core::EnvRequirement::EnvAllOf { vars }
            | anodizer_core::EnvRequirement::EnvAnyOf { vars } =>
                !vars.iter().any(|v| v == OIDC_URL || v == OIDC_TOKEN),
            _ => true,
        }),
        "literal-token auto mode must NOT name the OIDC vars: {reqs:?}"
    );
    assert_eq!(
        reqs,
        vec![anodizer_core::EnvRequirement::Tool {
            name: "npm".to_string(),
        }],
        "the only requirement is the npm tool: {reqs:?}"
    );

    // Preflight passes with an empty env — no credential var is demanded.
    let report = evaluate_requirements(&reqs, &[]);
    assert!(
        report.ok(),
        "literal-token auto preflight should pass with no env: {report}"
    );
}

#[test]
fn requirements_token_mode_still_requires_npm_token() {
    let publisher = NpmPublisher::new();
    let ctx = requirements_ctx(NpmAuthMode::Token);
    let reqs = publisher.requirements(&ctx);

    // NPM_TOKEN is mandatory.
    assert!(
        reqs.contains(&anodizer_core::EnvRequirement::EnvAnyOf {
            vars: vec!["NPM_TOKEN".to_string()],
        }),
        "token mode must require NPM_TOKEN: {reqs:?}"
    );

    // No token in the env → preflight fails.
    let report = evaluate_requirements(&reqs, &[OIDC_URL, OIDC_TOKEN]);
    assert!(
        !report.ok(),
        "token mode must fail without NPM_TOKEN even if OIDC env is present"
    );
}

// Rollback (`npm unpublish`) — best-effort teardown of already-pushed packages

/// A `PublishEvidence` carrying the npm rollback coordinates in `targets`.
fn npm_evidence(
    targets: Vec<anodizer_core::publish_evidence::NpmTargetSnapshot>,
) -> anodizer_core::PublishEvidence {
    let mut e = anodizer_core::PublishEvidence::new("npm");
    e.extra = anodizer_core::PublishEvidenceExtra::Npm(anodizer_core::publish_evidence::NpmExtra {
        npm_targets: targets,
    });
    e
}

/// One recorded npm package whose rollback token is read from `token_env`.
fn npm_target(token_env: &str) -> anodizer_core::publish_evidence::NpmTargetSnapshot {
    anodizer_core::publish_evidence::NpmTargetSnapshot {
        target: "demo".to_string(),
        package: "demo".to_string(),
        version: "1.2.3".to_string(),
        registry: "https://registry.npmjs.org".to_string(),
        registry_carries_secret: false,
        dist_tag: "latest".to_string(),
        token_env_var: token_env.to_string(),
        publisher_user: None,
    }
}

#[test]
fn rollback_warns_and_returns_ok_when_no_targets_recorded() {
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .crates(vec![demo_crate()])
        .build();
    let capture = anodizer_core::log::LogCapture::new();
    ctx.with_log_capture(capture.clone());

    NpmPublisher::new()
        .rollback(&mut ctx, &npm_evidence(Vec::new()))
        .expect("rollback is best-effort and returns Ok");

    let warns = capture.warn_messages();
    assert!(
        warns
            .iter()
            .any(|m| m.contains("npm") && m.contains("published packages")),
        "empty-evidence rollback must emit the no-targets warning: {warns:?}"
    );
    // The per-target loop never runs, so the tally line is absent.
    assert!(
        !capture
            .all_messages()
            .iter()
            .any(|(_, m)| m.contains("rollback complete")),
        "no-targets rollback must return before the per-target tally"
    );
}

#[test]
fn rollback_skips_target_whose_token_env_is_unset() {
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .env("NPM_TOKEN", "")
        .crates(vec![demo_crate()])
        .build();
    let capture = anodizer_core::log::LogCapture::new();
    ctx.with_log_capture(capture.clone());

    let err = NpmPublisher::new()
        .rollback(&mut ctx, &npm_evidence(vec![npm_target("NPM_TOKEN")]))
        .expect_err("a version left on the registry fails the row");
    assert!(
        format!("{err:#}").starts_with("npm rollback left 1 target in place: demo@1.2.3; "),
        "{err:#}"
    );

    let warns = capture.warn_messages();
    assert!(
        warns
            .iter()
            .any(|m| m.contains("env var $NPM_TOKEN is unset")),
        "a token-less target must be skipped with the manual-unpublish warning: {warns:?}"
    );
    // The tally still runs and counts the skipped target as a failure.
    let msgs = capture.all_messages();
    assert!(
        msgs.iter()
            .any(|(_, m)| m.contains("rollback complete") && m.contains("1 failure")),
        "the tally must count the token-less target as a failure: {msgs:?}"
    );
}

/// A token-bearing target is actually unpublished: `write_npmrc` +
/// `run_npm_unpublish` run against a fake `npm` on PATH that exits 0.
#[cfg(unix)]
#[test]
#[serial_test::serial(npm_counter, path_env)]
fn rollback_unpublishes_recorded_target_with_valid_token() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).expect("bin dir");
    let npm = bin_dir.join("npm");
    anodizer_core::test_helpers::fake_tool::write_executable_script(&npm, "#!/bin/sh\nexit 0\n");

    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .env("NPM_TOKEN", "npm-rollback-tok")
        .crates(vec![demo_crate()])
        .build();
    let capture = anodizer_core::log::LogCapture::new();
    ctx.with_log_capture(capture.clone());

    let _g = anodizer_core::test_helpers::env::env_mutex()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let _path = EnvGuard::set("PATH", format!("{}:{}", bin_dir.display(), orig_path));

    let res = NpmPublisher::new().rollback(&mut ctx, &npm_evidence(vec![npm_target("NPM_TOKEN")]));

    res.expect("rollback is best-effort and returns Ok");

    let msgs = capture.all_messages();
    assert!(
        msgs.iter()
            .any(|(_, m)| m.contains("unpublished 'demo@1.2.3'")),
        "a token-bearing target must be unpublished via npm: {msgs:?}"
    );
    assert!(
        msgs.iter()
            .any(|(_, m)| m.contains("rollback complete") && m.contains("1 package unpublished")),
        "the tally must report the successful unpublish: {msgs:?}"
    );
}

/// The fake `npm` a rollback answer test runs: `unpublish` exits with
/// `unpublish_stderr` (or 0 when empty), and `view` prints `view_stdout` and
/// exits 0, or prints `view_stderr` and exits 1 when `view_stdout` is empty.
/// `whoami` and `access` run the shell given for them.
#[cfg(unix)]
fn npm_answering_with(
    bin_dir: &std::path::Path,
    unpublish_stderr: &str,
    view_stdout: &str,
    view_stderr: &str,
    whoami: &str,
    access: &str,
) {
    let unpublish = if unpublish_stderr.is_empty() {
        "exit 0".to_string()
    } else {
        format!("printf '%s\\n' '{unpublish_stderr}' >&2; exit 1")
    };
    let view = if view_stdout.is_empty() {
        format!("printf '%s\\n' '{view_stderr}' >&2; exit 1")
    } else {
        format!("printf '%s\\n' '{view_stdout}'; exit 0")
    };
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &bin_dir.join("npm"),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$(dirname \"$0\")/calls.log\"\nfor a in \"$@\"; do\n  case \"$a\" in\n    unpublish) {unpublish} ;;\n    view) {view} ;;\n    whoami) {whoami} ;;\n    access) {access} ;;\n  esac\ndone\nexit 2\n"
        ),
    );
}

/// Run the npm rollback of one `demo@1.2.3` target against the fake `npm`
/// [`npm_answering`] writes, returning the result and every logged line.
#[cfg(unix)]
fn npm_rollback_answering(
    unpublish_stderr: &str,
    view_stdout: &str,
    view_stderr: &str,
) -> (anyhow::Result<()>, Vec<String>) {
    let (res, msgs, _) = npm_rollback_of(
        "demo",
        "https://registry.npmjs.org",
        None,
        unpublish_stderr,
        view_stdout,
        view_stderr,
        "exit 0",
        "exit 0",
    );
    (res, msgs)
}

/// [`npm_rollback_answering`] for a target named `package` on `registry`,
/// recorded as published by `publisher_user`, with the fake's `whoami` and
/// `access` answers given; also returns every argv the fake was called with.
#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn npm_rollback_of(
    package: &str,
    registry: &str,
    publisher_user: Option<&str>,
    unpublish_stderr: &str,
    view_stdout: &str,
    view_stderr: &str,
    whoami: &str,
    access: &str,
) -> (anyhow::Result<()>, Vec<String>, String) {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).expect("bin dir");
    npm_answering_with(
        &bin_dir,
        unpublish_stderr,
        view_stdout,
        view_stderr,
        whoami,
        access,
    );
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .env("NPM_TOKEN", "npm-rollback-tok")
        .crates(vec![demo_crate()])
        .build();
    let capture = anodizer_core::log::LogCapture::new();
    ctx.with_log_capture(capture.clone());
    let _g = anodizer_core::test_helpers::env::env_mutex()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let _path = EnvGuard::set("PATH", format!("{}:{}", bin_dir.display(), orig_path));
    let mut target = npm_target("NPM_TOKEN");
    target.package = package.to_string();
    target.registry = registry.to_string();
    target.publisher_user = publisher_user.map(str::to_string);
    let res = NpmPublisher::new().rollback(&mut ctx, &npm_evidence(vec![target]));
    let msgs = capture.all_messages().into_iter().map(|(_, m)| m).collect();
    let calls = std::fs::read_to_string(bin_dir.join("calls.log")).unwrap_or_default();
    (res, msgs, calls)
}

/// A rollback run again after an earlier pass unpublished the version gets
/// npm's `E404`, and `npm view demo` with the same token lists the package
/// without that version: the version is gone, so the row converges.
#[cfg(unix)]
#[test]
#[serial_test::serial(npm_counter, path_env)]
fn rollback_of_an_already_unpublished_version_converges() {
    let (res, msgs) = npm_rollback_answering("npm error code E404", r#"["1.2.2"]"#, "");
    res.expect("an absent version converges");
    assert!(
        msgs.iter().any(|m| m
            == "npm rollback complete — 0 packages unpublished, 1 package already absent, 0 packages left in place by design, 0 failures"),
        "{msgs:?}"
    );
}

/// A rollback run again after an earlier pass unpublished the package's
/// only version gets `E404` from the unpublish and from `npm view demo`:
/// the registry holds no such package, so the row converges and says so.
#[cfg(unix)]
#[test]
#[serial_test::serial(npm_counter, path_env)]
fn rollback_of_a_package_whose_last_version_is_gone_converges() {
    let (res, msgs) = npm_rollback_answering("npm error code E404", "", "npm error code E404");
    res.expect("a package the registry no longer holds converges");
    assert!(
        msgs.iter()
            .any(|m| m == "'demo@1.2.3' already absent: the registry holds no package 'demo'"),
        "{msgs:?}"
    );
    assert!(
        msgs.iter().any(|m| m
            == "npm rollback complete — 0 packages unpublished, 1 package already absent, 0 packages left in place by design, 0 failures"),
        "{msgs:?}"
    );
}

/// An `E404` the same token cannot back with a read of the package (the
/// view refuses the token) is no proof the version is gone: the row fails
/// as absence unproven, which `tag rollback --force` passes.
#[cfg(unix)]
#[test]
#[serial_test::serial(npm_counter, path_env)]
fn an_e404_the_token_cannot_back_with_a_read_of_the_package_fails_the_row() {
    for code in ["E401", "E403"] {
        let (res, msgs) =
            npm_rollback_answering("npm error code E404", "", &format!("npm error code {code}"));
        let err = res.expect_err("an unproven E404 fails the row");
        assert!(
            err.downcast_ref::<anodizer_core::AbsenceUnproven>()
                .is_some(),
            "{code}: {err:#}"
        );
        assert!(
            format!("{err:#}")
                .starts_with("npm rollback could not show 1 target absent: demo@1.2.3; "),
            "{code}: {err:#}"
        );
        assert!(
            msgs.iter()
                .any(|m| m
                    .contains("cannot tell an absent target from one this credential cannot see")),
            "{code}: {msgs:?}"
        );
    }
}

/// A whole-package `E404` is an absence only when the token could have seen
/// the package. On registry.npmjs.org an unscoped package is public, so a
/// logged-in token is enough. Anywhere else, and for a scoped package, the
/// token must still be the user the run recorded as publishing it
/// (`npm whoami`), and that user's package listing, read before the
/// unpublish, must name the package: npm answers `E404` to an anonymous
/// reader and to a user outside a private package's access (token B reading
/// user A's restricted `@acme/demo`) as well.
#[cfg(unix)]
#[test]
#[serial_test::serial(npm_counter, path_env)]
fn a_package_e404_is_absent_only_for_a_token_that_could_see_the_package() {
    const NPMJS: &str = "https://registry.npmjs.org";
    const PRIVATE: &str = "https://npm.example.test";
    let refuse = "printf '%s\\n' 'npm error code E401' >&2; exit 1";
    let user = |name: &str| format!("printf '%s\\n' '{name}'; exit 0");
    let lists = |json: &str| format!("printf '%s\\n' '{json}'; exit 0");
    let none = lists("{}");
    let acme = user("acme");
    let user_b = user("userb");
    let lists_scoped = lists(r#"{"@acme/demo":"read-write"}"#);
    let lists_demo = lists(r#"{"demo":"read-write"}"#);
    // (package, registry, recorded user, whoami, access, absent, reason, asks whoami, asks access)
    type Case<'a> = (
        &'a str,
        &'a str,
        Option<&'a str>,
        &'a str,
        &'a str,
        bool,
        &'a str,
        bool,
        bool,
    );
    let cases: [Case; 11] = [
        ("demo", NPMJS, None, "exit 0", refuse, true, "", true, false),
        (
            "demo",
            NPMJS,
            None,
            acme.as_str(),
            none.as_str(),
            true,
            "",
            true,
            false,
        ),
        (
            "demo",
            NPMJS,
            None,
            refuse,
            "exit 0",
            false,
            "`npm whoami` with the same token on https://registry.npmjs.org answered: npm error code E401",
            true,
            false,
        ),
        (
            "@acme/demo",
            NPMJS,
            Some("acme"),
            acme.as_str(),
            lists_scoped.as_str(),
            true,
            "",
            true,
            true,
        ),
        (
            "demo",
            PRIVATE,
            Some("acme"),
            acme.as_str(),
            lists_demo.as_str(),
            true,
            "",
            true,
            true,
        ),
        (
            "demo",
            PRIVATE,
            None,
            acme.as_str(),
            lists_demo.as_str(),
            false,
            "the run record names no npm user that published demo",
            false,
            false,
        ),
        (
            "@acme/demo",
            NPMJS,
            None,
            acme.as_str(),
            lists_scoped.as_str(),
            false,
            "the run record names no npm user that published @acme/demo",
            false,
            false,
        ),
        (
            "@acme/demo",
            NPMJS,
            Some("acme"),
            user_b.as_str(),
            lists_scoped.as_str(),
            false,
            "`npm whoami` with the same token names 'userb', and the run record says 'acme' published @acme/demo",
            true,
            false,
        ),
        (
            "@acme/demo",
            NPMJS,
            Some("acme"),
            refuse,
            lists_scoped.as_str(),
            false,
            "`npm whoami` with the same token on https://registry.npmjs.org answered: npm error code E401",
            true,
            false,
        ),
        (
            "@acme/demo",
            NPMJS,
            Some("acme"),
            acme.as_str(),
            none.as_str(),
            false,
            "`npm access list packages acme --json`, read with the same token before the unpublish, does not list @acme/demo",
            true,
            true,
        ),
        (
            "demo",
            PRIVATE,
            Some("acme"),
            acme.as_str(),
            refuse,
            false,
            "`npm access list packages acme --json` with the same token on https://npm.example.test answered: npm error code E401",
            true,
            true,
        ),
    ];
    for (package, registry, recorded, whoami, access, absent, reason, asks_whoami, asks_access) in
        cases
    {
        let (res, msgs, calls) = npm_rollback_of(
            package,
            registry,
            recorded,
            "npm error code E404",
            "",
            "npm error code E404",
            whoami,
            access,
        );
        let case = format!("{package} on {registry} recorded {recorded:?} whoami {whoami}");
        if absent {
            res.unwrap_or_else(|e| panic!("{case}: {e:#}"));
            assert!(
                msgs.iter().any(|m| m
                    == &format!("'{package}@1.2.3' already absent: the registry holds no package '{package}'")),
                "{case}: {msgs:?}"
            );
        } else {
            let err = res.expect_err("an unproven package E404 fails the row");
            assert!(
                err.downcast_ref::<anodizer_core::AbsenceUnproven>()
                    .is_some(),
                "{case}: {err:#}"
            );
            assert!(
                msgs.iter().any(|m| m.starts_with(&format!("could not show '{package}@1.2.3' unpublished: npm: `npm unpublish {package}@1.2.3` answered E404 (npm error code E404) and so did `npm view {package}`; cannot tell an absent target from one this credential cannot see: "))
                    && m.contains(reason)),
                "{case}: {msgs:#?}"
            );
        }
        assert_eq!(calls.contains("whoami"), asks_whoami, "{case}: {calls}");
        assert_eq!(
            calls.contains("access list packages acme --json"),
            asks_access,
            "{case}: {calls}"
        );
        if asks_access {
            let access_at = calls.find("access list").expect("asked");
            let unpublish_at = calls.find("unpublish").expect("unpublished");
            assert!(
                access_at < unpublish_at,
                "{case}: the listing is read before the unpublish: {calls}"
            );
        }
    }
}

/// An `E404` on the unpublish while `npm view` still lists the version is
/// a contradiction, never an absent version: the row fails.
#[cfg(unix)]
#[test]
#[serial_test::serial(npm_counter, path_env)]
fn an_e404_while_the_package_still_lists_the_version_fails_the_row() {
    let (res, msgs) = npm_rollback_answering("npm error code E404", r#"["1.2.2","1.2.3"]"#, "");
    res.expect_err("a listed version is not absent");
    assert!(
        msgs.iter().any(|m| m.contains("still lists 1.2.3")),
        "{msgs:?}"
    );
}

/// A token the registry refuses (`E401`, `E403`) fails the row: the
/// version may still be live.
#[cfg(unix)]
#[test]
#[serial_test::serial(npm_counter, path_env)]
fn a_refused_token_fails_the_row() {
    for code in ["E401", "E403"] {
        let (res, msgs) = npm_rollback_answering(&format!("npm error code {code}"), "", "");
        let err = res.expect_err("a refused token fails the row");
        assert!(
            err.downcast_ref::<anodizer_core::LeftInPlaceByDesign>()
                .is_none(),
            "{code}: {err:#}"
        );
        assert!(
            msgs.iter()
                .any(|m| m.starts_with("failed to unpublish 'demo@1.2.3': ") && m.contains(code)),
            "{code}: {msgs:?}"
        );
    }
}

/// Past npm's 72-hour window the registry refuses the unpublish with
/// `E405`, which no later run changes: the version is left in place by
/// design, named with the deprecation command, and does not fail the row.
#[cfg(unix)]
#[test]
#[serial_test::serial(npm_counter, path_env)]
fn rollback_past_the_unpublish_window_leaves_the_version_by_design() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).expect("bin dir");
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &bin_dir.join("npm"),
        "#!/bin/sh\necho 'npm error code E405' >&2\necho 'npm error 405 Method Not Allowed - DELETE https://registry.npmjs.org/demo/-rev/1 - You can no longer unpublish this package.' >&2\nexit 1\n",
    );
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .env("NPM_TOKEN", "npm-rollback-tok")
        .crates(vec![demo_crate()])
        .build();
    let capture = anodizer_core::log::LogCapture::new();
    ctx.with_log_capture(capture.clone());
    let _g = anodizer_core::test_helpers::env::env_mutex()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let _path = EnvGuard::set("PATH", format!("{}:{}", bin_dir.display(), orig_path));

    let err = NpmPublisher::new()
        .rollback(&mut ctx, &npm_evidence(vec![npm_target("NPM_TOKEN")]))
        .expect_err("a refused unpublish is left in place by design");
    let by_design = err
        .downcast_ref::<anodizer_core::LeftInPlaceByDesign>()
        .unwrap_or_else(|| panic!("left in place by design: {err:#}"));
    assert_eq!(by_design.targets.len(), 1, "{by_design:?}");
    let msgs = capture.all_messages();
    assert!(
        msgs.iter().any(|(_, m)| m
            == "npm rollback complete — 0 packages unpublished, 0 packages already absent, 1 package left in place by design, 0 failures"),
        "{msgs:?}"
    );
    assert!(
        capture
            .warn_messages()
            .iter()
            .any(|m| m.contains("npm deprecate ")),
        "{msgs:?}"
    );
}

/// A record written before `registry_carries_secret` existed is read as
/// carrying one, so a failed unpublish names the registry by its origin
/// only, in the command echo and in the warning that quotes npm's output.
#[cfg(unix)]
#[test]
#[serial_test::serial(npm_counter, path_env)]
fn an_old_record_without_the_flag_is_rolled_back_naming_only_the_origin() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).expect("bin dir");
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &bin_dir.join("npm"),
        "#!/bin/sh\necho \"npm error 404 $*\" >&2\nexit 1\n",
    );
    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .env("NPM_TOKEN", "npm-rollback-tok")
        .crates(vec![demo_crate()])
        .build();
    let capture = anodizer_core::log::LogCapture::new();
    ctx.with_log_capture(capture.clone());
    let target: anodizer_core::publish_evidence::NpmTargetSnapshot =
        serde_json::from_value(serde_json::json!({
            "target": "demo",
            "package": "demo",
            "version": "1.2.3",
            "registry": "https://npm.example.com/S3CRETpath42/",
            "dist_tag": "latest",
            "token_env_var": "NPM_TOKEN",
        }))
        .expect("an old record decodes");
    assert!(target.registry_carries_secret);
    assert!(anodizer_core::publish_evidence::NpmTargetSnapshot::default().registry_carries_secret);

    let _g = anodizer_core::test_helpers::env::env_mutex()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let _path = EnvGuard::set("PATH", format!("{}:{}", bin_dir.display(), orig_path));
    let err = NpmPublisher::new()
        .rollback(&mut ctx, &npm_evidence(vec![target]))
        .expect_err("a version left published fails the row");
    let err = format!("{err:#}");
    assert!(
        err.starts_with("npm rollback left 1 target in place: demo@1.2.3; "),
        "{err}"
    );
    assert!(!err.contains("S3CRETpath42"), "{err}");

    let msgs: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
    assert!(
        msgs.iter()
            .any(|m| m.contains("failed to unpublish 'demo@1.2.3'")),
        "the unpublish ran and failed: {msgs:?}"
    );
    assert!(msgs.iter().all(|m| !m.contains("S3CRETpath42")), "{msgs:?}");
    assert!(
        msgs.iter()
            .any(|m| m.contains("--registry https://npm.example.com")),
        "the command echo names the origin: {msgs:?}"
    );
}

// promote (live): dist-tag re-tag driven through a fake `npm` on PATH

/// Postinstall + Version selector: `resolve_version` returns the version
/// verbatim (no `dist-tag ls` spawn) and the single metapackage is re-tagged
/// with `npm dist-tag add <pkg>@<ver> <to>`. Proves the retag_config postinstall
/// path, dist_tag_add success bookkeeping, and the promoted outcome.
#[cfg(unix)]
#[test]
#[serial_test::serial(npm_counter, path_env)]
fn promote_postinstall_version_retags_metapackage() {
    use super::promote::NpmPromoter;
    use anodizer_core::promote::{Promotable, PromoteRequest, PromoteSelector, PromoteStatus};

    let tmp = tempfile::TempDir::new().expect("tmp");
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).expect("bin dir");
    let calls = tmp.path().join("calls");

    let npm = bin_dir.join("npm");
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &npm,
        &format!(
            r#"#!/bin/sh
# The flags npm reads before its subcommand (--userconfig, --registry) each
# take a value, so step past both words to reach the subcommand.
while case "$1" in --*) true ;; *) false ;; esac; do shift 2; done
if [ "$1" = "dist-tag" ] && [ "$2" = "add" ]; then
  echo "$3 $4" >> "{calls}"
  exit 0
fi
exit 0
"#,
            calls = calls.display()
        ),
    );

    let ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .env("NPM_TOKEN", "fake-token")
        .crates(vec![demo_crate()])
        .build();
    let mut ctx = ctx;
    ctx.config.npms = Some(vec![npm_cfg()]);

    let _g = anodizer_core::test_helpers::env::env_mutex()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let _path = EnvGuard::set("PATH", format!("{}:{}", bin_dir.display(), orig_path));

    let selector = PromoteSelector::Version("1.2.3".to_string());
    let outcome = NpmPromoter::default().promote(&PromoteRequest {
        from: "next".to_string(),
        to: "latest".to_string(),
        selector: &selector,
        dry_run: false,
        ctx: &ctx,
    });

    let outcome = outcome.expect("postinstall version promote must succeed");
    assert_eq!(outcome.status, PromoteStatus::Promoted);
    assert_eq!(
        outcome.what.as_deref(),
        Some("1 package"),
        "one metapackage re-tagged"
    );
    let recorded = std::fs::read_to_string(&calls).unwrap_or_default();
    assert!(
        recorded.contains("anodizer-demo@1.2.3 latest"),
        "the metapackage must be re-tagged to the target dist-tag; got {recorded:?}"
    );
}

/// optional-deps + Newest selector: `resolve_version` reads the current version
/// under the from-tag via `npm dist-tag ls`, then re-tags the metapackage and
/// (per `npm view … optionalDependencies`) each platform package. An empty
/// optionalDependencies family exercises the parse-empty path, so only the
/// metapackage is re-tagged. Proves resolve_version(Newest), platform_packages,
/// and the optional-deps branch of retag_config.
#[cfg(unix)]
#[test]
#[serial_test::serial(npm_counter, path_env)]
fn promote_optional_deps_newest_reads_dist_tag_and_family() {
    use super::promote::NpmPromoter;
    use anodizer_core::promote::{Promotable, PromoteRequest, PromoteSelector, PromoteStatus};

    let tmp = tempfile::TempDir::new().expect("tmp");
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).expect("bin dir");
    let calls = tmp.path().join("calls");

    let npm = bin_dir.join("npm");
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &npm,
        &format!(
            r#"#!/bin/sh
# The flags npm reads before its subcommand (--userconfig, --registry) each
# take a value, so step past both words to reach the subcommand.
while case "$1" in --*) true ;; *) false ;; esac; do shift 2; done
case "$1 $2" in
  "dist-tag ls")
    echo "$1 $2 $3" >> "{calls}"
    echo "next: 1.2.3"
    echo "latest: 1.1.0"
    exit 0
    ;;
  "dist-tag add")
    echo "add $3 $4" >> "{calls}"
    exit 0
    ;;
esac
if [ "$1" = "view" ]; then
  echo "view" >> "{calls}"
  echo "{{}}"
  exit 0
fi
exit 0
"#,
            calls = calls.display()
        ),
    );

    let mut ctx = TestContextBuilder::new()
        .project_name("demo")
        .tag("v1.2.3")
        .env("NPM_TOKEN", "fake-token")
        .crates(vec![demo_crate()])
        .build();
    ctx.config.npms = Some(vec![opt_cfg()]);

    let _g = anodizer_core::test_helpers::env::env_mutex()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let orig_path = std::env::var("PATH").unwrap_or_default();
    let _path = EnvGuard::set("PATH", format!("{}:{}", bin_dir.display(), orig_path));

    let selector = PromoteSelector::Newest;
    let outcome = NpmPromoter::default().promote(&PromoteRequest {
        from: "next".to_string(),
        to: "latest".to_string(),
        selector: &selector,
        dry_run: false,
        ctx: &ctx,
    });

    let outcome = outcome.expect("optional-deps newest promote must succeed");
    assert_eq!(outcome.status, PromoteStatus::Promoted);
    let recorded = std::fs::read_to_string(&calls).unwrap_or_default();
    // The from-tag (`next`) version was read via dist-tag ls …
    assert!(
        recorded.contains("dist-tag ls"),
        "Newest must query the current from-tag version; got {recorded:?}"
    );
    // … then the metapackage was re-tagged at that resolved version (1.2.3).
    assert!(
        recorded.contains("add demo@1.2.3 latest"),
        "the metapackage must be re-tagged at the from-tag version; got {recorded:?}"
    );
    // … and the platform family was listed via `npm view` (empty here).
    assert!(
        recorded.contains("view"),
        "the optional-deps family must be listed via npm view; got {recorded:?}"
    );
}

/// Under OIDC the token-exchange credentials ride on the `npm publish` child
/// alone. npm's stderr is embedded in the error, so it is masked against the
/// env that child was given.
#[cfg(unix)]
#[test]
#[serial_test::serial(path_env)]
fn a_failed_npm_publish_redacts_the_oidc_env_it_was_given() {
    let tools = anodizer_core::test_helpers::fake_tool::FakeToolDir::new();
    tools
        .tool("npm")
        .script("echo \"npm error exchange with $ACTIONS_ID_TOKEN_REQUEST_TOKEN refused\" >&2\nexit 1\n")
        .install();
    let _path = tools.activate();
    let tmp = tempfile::tempdir().unwrap();
    let auth = super::auth::NpmAuth::Oidc(vec![(
        "ACTIONS_ID_TOKEN_REQUEST_TOKEN".to_string(),
        "hunter2-oidc-request-token".to_string(),
    )]);
    let policy = anodizer_core::retry::RetryPolicy {
        max_attempts: 1,
        base_delay: std::time::Duration::from_millis(1),
        max_delay: std::time::Duration::from_millis(1),
    };
    let (log, capture) = anodizer_core::log::StageLogger::with_capture(
        "publish",
        anodizer_core::log::Verbosity::Verbose,
    );
    let err = super::publish::run_npm_publish(
        &tmp.path().join("app-1.0.0.tgz"),
        tmp.path(),
        &anodizer_core::http::RenderedUrl::new("https://registry.npmjs.org/".into(), false),
        "latest",
        None,
        &auth,
        &policy,
        None,
        &log,
    )
    .unwrap_err();
    let text = format!("{err:#}");
    assert!(
        text.contains("exchange with") && text.contains("refused"),
        "npm's diagnostic must still be embedded: {text}"
    );
    assert!(
        !text.contains("hunter2-oidc-request-token"),
        "the OIDC request token leaked into the error: {text}"
    );
    let logged = capture.all_messages();
    assert!(
        logged
            .iter()
            .any(|(_, m)| m.contains("running npm publish")),
        "the verbose echo must be captured: {logged:?}"
    );
    assert!(
        !logged
            .iter()
            .any(|(_, m)| m.contains("hunter2-oidc-request-token")),
        "the OIDC request token leaked into the log: {logged:?}"
    );
}

/// One `demo` artifact of `kind` on `target`, backed by a real file, with
/// `amd64_variant` metadata when a level is given.
fn variant_artifact(
    dir: &std::path::Path,
    kind: ArtifactKind,
    target: &str,
    amd64_variant: Option<&str>,
) -> Artifact {
    let path = dir.join(format!("demo-{target}"));
    std::fs::write(&path, format!("ELF-{target}").as_bytes()).expect("write fake artifact");
    let mut metadata = std::collections::HashMap::new();
    metadata.insert("sha256".to_string(), "11".repeat(32));
    if let Some(v) = amd64_variant {
        metadata.insert("amd64_variant".to_string(), v.to_string());
    }
    Artifact {
        kind,
        path,
        name: "demo".to_string(),
        target: Some(target.to_string()),
        crate_name: "demo".to_string(),
        metadata,
        size: None,
    }
}

/// An npm postinstall `url_template` renders the archive's own target
/// variant: the ABI of its triple and the amd64 level its metadata records.
#[test]
fn npm_url_template_renders_the_target_variant() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let render = |target: &str, amd64_variant: Option<&str>| {
        let mut ctx = TestContextBuilder::new()
            .project_name("demo")
            .crates(vec![demo_crate()])
            .build();
        ctx.artifacts.add(variant_artifact(
            tmp.path(),
            ArtifactKind::Archive,
            target,
            amd64_variant,
        ));
        let cfg = NpmConfig {
            url_template: Some(
                "https://example.com/{{ Os }}_{{ Arch }}{{ targetVariant . }}".to_string(),
            ),
            amd64_variant: amd64_variant.map(|_| anodizer_core::config::Amd64Variant::V3),
            ..npm_cfg()
        };
        let bins = collect_platform_binaries(&ctx, &cfg, "demo", "1.2.3", &ctx.logger("publish"))
            .expect("collect");
        assert_eq!(bins.len(), 1, "one platform binary for one archive");
        bins[0].url.clone()
    };
    assert_eq!(
        render("x86_64-unknown-linux-gnu", None),
        "https://example.com/linux_amd64_gnu"
    );
    assert_eq!(
        render("x86_64-unknown-linux-musl", None),
        "https://example.com/linux_amd64_musl"
    );
    assert_eq!(
        render("x86_64-unknown-linux-gnu", Some("v3")),
        "https://example.com/linux_amd64v3_gnu"
    );
}

/// A `platform_name_template` renders each binary's own target variant, so a
/// musl and a glibc build, and a tuned amd64 build, get distinct package
/// names.
#[test]
fn npm_platform_name_template_renders_the_target_variant() {
    let tmp = tempfile::TempDir::new().expect("tmp");
    let names = |binaries: &[(&str, Option<&str>)]| {
        let mut ctx = TestContextBuilder::new()
            .sealed_env()
            .project_name("demo")
            .tag("v1.2.3")
            .crates(vec![demo_crate()])
            .build();
        for (target, amd64_variant) in binaries {
            ctx.artifacts.add(variant_artifact(
                tmp.path(),
                ArtifactKind::UploadableBinary,
                target,
                *amd64_variant,
            ));
        }
        let cfg = NpmConfig {
            scope: None,
            platform_name_template: Some(
                "app-{{ Os }}-{{ Arch }}{{ targetVariant . }}".to_string(),
            ),
            amd64_variant: binaries
                .iter()
                .any(|(_, v)| v.is_some())
                .then_some(anodizer_core::config::Amd64Variant::V3),
            ..opt_cfg()
        };
        let layout = generate_layout(&ctx, &cfg, "demo", "1.2.3", None, &ctx.logger("publish"))
            .expect("layout");
        let mut names: Vec<String> = layout.platforms.iter().map(|p| p.name.clone()).collect();
        names.sort();
        names
    };
    assert_eq!(
        names(&[
            ("x86_64-unknown-linux-musl", None),
            ("x86_64-unknown-linux-gnu", None),
        ]),
        ["app-linux-amd64_gnu", "app-linux-amd64_musl"]
    );
    assert_eq!(
        names(&[("x86_64-unknown-linux-gnu", Some("v3"))]),
        ["app-linux-amd64v3_gnu"]
    );
}

/// npm installs as `npm.cmd` on Windows, with no `npm.exe`. The publisher's
/// shared command runs it there by its bare name: this spawns the host's real
/// npm, skipped where none is installed.
#[cfg(windows)]
#[test]
#[serial_test::serial(path_env)]
fn the_npm_command_runs_the_windows_npm_script() {
    if !anodizer_core::tool_detect::on_path("npm") {
        eprintln!("npm is not installed; nothing to spawn");
        return;
    }
    let program = std::path::PathBuf::from(anodizer_core::tool_detect::program("npm"));
    assert!(
        program
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd")),
        "npm resolves to {program:?}"
    );
    let tmp = tempfile::tempdir().unwrap();
    let out = super::publish::npm_command(tmp.path(), "https://registry.npmjs.org")
        .arg("--version")
        .output()
        .expect("spawn npm through the shared command");
    assert!(out.status.success(), "{out:?}");
    let version = String::from_utf8_lossy(&out.stdout);
    assert!(
        version
            .trim()
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit()),
        "npm --version printed {version:?}"
    );
}

/// A token templated into `registry:` reaches npm's `--registry`, and neither
/// the echo nor npm's own failure text (which names the registry it called)
/// prints it.
#[cfg(unix)]
#[test]
#[serial_test::serial(path_env)]
fn a_registry_carrying_a_rendered_secret_is_never_printed_with_it() {
    const SECRET: &str = "GISTSECRETid4242";
    let mut ctx = TestContextBuilder::new().build();
    ctx.template_vars_mut().set_env("GIST_ID", SECRET);
    let registry = super::manifest::resolve_registry(
        &ctx,
        &NpmConfig {
            registry: Some("https://npm.example/{{ .Env.GIST_ID }}/".into()),
            ..npm_cfg()
        },
    )
    .expect("render");
    assert_eq!(registry.as_str(), "https://npm.example/GISTSECRETid4242");
    assert!(registry.carries_secret());
    assert!(!registry.display().contains(SECRET));

    let tools = anodizer_core::test_helpers::fake_tool::FakeToolDir::new();
    tools
        .tool("npm")
        .script(
            "for a in \"$@\"; do case \"$prev\" in --registry) reg=$a;; esac; \
             case \"$a\" in --registry=*) reg=${a#--registry=};; esac; prev=$a; done\n\
             echo \"npm error 404 Not Found - PUT $reg/app - Not found\" >&2\n\
             echo \"npm error 404 Not Found - PUT $reg/app - Not found\"\n\
             exit 1\n",
        )
        .install();
    let _path = tools.activate();
    let tmp = tempfile::tempdir().unwrap();
    let policy = anodizer_core::retry::RetryPolicy {
        max_attempts: 1,
        base_delay: std::time::Duration::from_millis(1),
        max_delay: std::time::Duration::from_millis(1),
    };
    let (log, capture) = anodizer_core::log::StageLogger::with_capture(
        "publish",
        anodizer_core::log::Verbosity::Verbose,
    );
    let err = super::publish::run_npm_publish(
        &tmp.path().join("app-1.0.0.tgz"),
        tmp.path(),
        &registry,
        "latest",
        None,
        &super::auth::NpmAuth::Token("tok".into()),
        &policy,
        None,
        &log,
    )
    .unwrap_err();
    let text = format!("{err:#}");
    assert!(
        text.contains("PUT $NPM_REGISTRY_URL_SECRET/"),
        "npm's diagnostic is kept with the registry masked: {text}"
    );
    assert!(
        !text.contains(SECRET),
        "the secret reached the error: {text}"
    );
    let unpublish =
        super::publish::run_npm_unpublish("app", "1.0.0", tmp.path(), &registry, None, &log)
            .unwrap_err();
    assert!(!format!("{unpublish:#}").contains(SECRET), "{unpublish:#}");
    let logged = capture.all_messages();
    assert!(
        logged
            .iter()
            .any(|(_, m)| m.contains("running npm publish")),
        "the echo is captured: {logged:?}"
    );
    assert!(
        !logged.iter().any(|(_, m)| m.contains(SECRET)),
        "the secret reached the log: {logged:?}"
    );
}

/// An `npms:` entry renders in the scope of the crate whose archives it
/// packs, in every config mode; an entry over two separately tagged crates
/// keeps the run's own version.
#[test]
fn an_npm_entry_renders_under_the_crate_whose_archives_it_packs_in_every_config_mode() {
    use anodizer_core::context::ContextOptions;
    use anodizer_core::test_helpers::tag_families::{
        SCOPE_MODES, scope_mode_config, scope_mode_ctx, scope_mode_version, two_family_repo,
    };
    for mode in SCOPE_MODES {
        let repo = two_family_repo();
        let mut ctx = scope_mode_ctx(
            repo.path(),
            scope_mode_config(mode, |_| {}),
            ContextOptions::default(),
        );
        let crates: Vec<String> = ctx.config.crates.iter().map(|c| c.name.clone()).collect();
        for krate in &crates {
            ctx.artifacts.add(anodizer_core::artifact::Artifact {
                kind: anodizer_core::artifact::ArtifactKind::Archive,
                name: format!("{krate}.tar.gz"),
                path: repo.path().join(format!("{krate}.tar.gz")),
                target: Some("x86_64-unknown-linux-gnu".to_string()),
                crate_name: krate.clone(),
                metadata: Default::default(),
                size: None,
            });
        }
        let log = ctx.logger("npm");
        for (ids, expected) in [
            (
                Some(vec!["app".to_string()]),
                scope_mode_version(mode, "app"),
            ),
            (None, "1.0.0"),
        ] {
            let cfg = anodizer_core::config::NpmConfig {
                ids,
                ..Default::default()
            };
            let entry_crates = crate::npm::manifest::entry_crates(&ctx, &cfg);
            let version = anodizer_core::crate_scope::with_artifacts_crate_scope(
                &mut ctx,
                entry_crates.iter().map(String::as_str),
                "npm",
                &log,
                |ctx| Ok(ctx.version()),
            )
            .unwrap();
            assert_eq!(version, expected, "{mode}: {entry_crates:?}");
        }
        assert_eq!(ctx.version(), "1.0.0", "{mode}");
    }
}

/// npm reads the `_authToken` of a registry keyed by its URL up to the last
/// `/`, so the `--registry` flag and the `.npmrc` key must agree on the path:
/// `--registry http://host/npm` reads the token of `//host/` and npm answers
/// `ENEEDAUTH` for a token written under `//host/npm/`.
#[test]
fn the_registry_flag_reads_the_token_the_npmrc_keys_for_it() {
    let dir = tempfile::tempdir().unwrap();
    for registry in [
        "http://127.0.0.1:1/npm",
        "http://127.0.0.1:1/npm/",
        "https://example.com/artifactory/api/npm/npm-local",
        "https://registry.npmjs.org",
        "https://registry.npmjs.org/",
    ] {
        let npmrc = super::publish::write_npmrc(
            dir.path(),
            registry,
            &super::auth::NpmAuth::Token("tok".into()),
            None,
        )
        .unwrap();
        let body = std::fs::read_to_string(&npmrc).unwrap();
        let flags = super::publish::npm_config_flags(&npmrc, registry);
        let flag = flags[3]
            .trim_start_matches("https:")
            .trim_start_matches("http:");
        let key = &flag[..=flag.rfind('/').unwrap()];
        assert!(
            body.contains(&format!("\n{key}:_authToken=tok\n")),
            "{registry}: the flag {} reads the token of {key}, the .npmrc holds:\n{body}",
            flags[3]
        );
    }
}

/// The probe of `tag rollback` refuses a `platform_name_template` that reads
/// a variable the per-target scope does not seed, wherever the template
/// reads it: bare, as a `default` operand, in an `if` condition (Tera and Go
/// spellings), or a function reading the environment, a file or the clock.
/// A template reading every seeded variable is probed.
#[test]
fn the_burn_probe_refuses_a_platform_name_reading_a_run_variable_anywhere() {
    use super::platform_render::PLATFORM_NAME_VARS;
    use super::static_published_names;
    let crate_cfg = demo_crate_with_targets(
        &["x86_64-unknown-linux-gnu", "aarch64-apple-darwin"],
        &["x86_64-unknown-linux-musl"],
    );
    let ctx = TestContextBuilder::new()
        .sealed_env()
        .project_name("demo")
        .tag("v2.0.0")
        .crates(vec![crate_cfg])
        .build();
    let with_template = |t: &str| NpmConfig {
        scope: None,
        metapackage: Some("myapp".into()),
        bin: Some("myapp".into()),
        libc_aware: false,
        platform_name_template: Some(t.into()),
        ..Default::default()
    };
    let refused = [
        (
            r#"{{ ProjectName | default(value="x") }}-{{ Os }}-{{ NpmCpu }}"#,
            "[ProjectName]",
        ),
        (
            "myapp{% if Version %}-v{{ Version }}{% endif %}-{{ Os }}-{{ NpmCpu }}",
            "[Version]",
        ),
        ("myapp{{ if .Tag }}-x{{ end }}-{{ .Os }}", "[Tag]"),
        (
            r#"myapp-{{ .Os }}-{{ .Arch | default(value=Version) }}"#,
            "[Version]",
        ),
        (
            r#"myapp-{{ envOrDefault "PFX" "x" }}-{{ .Os }}"#,
            "[envOrDefault]",
        ),
        (r#"myapp-{{ isEnvSet "PFX" }}-{{ .Os }}"#, "[isEnvSet]"),
        (r#"myapp-{{ readFile "pfx.txt" }}-{{ .Os }}"#, "[readFile]"),
        (r#"myapp-{{ time "2006" }}-{{ .Os }}"#, "[time]"),
        ("myapp-{{ .Os }}-{{ .Env.PFX }}", "[Env]"),
        (
            "{{ ProjectName }}-{{ Os }}-{{ Version }}",
            "[ProjectName, Version]",
        ),
    ];
    for (template, named) in refused {
        let err = static_published_names(&ctx.config, "demo", &with_template(template))
            .expect_err(template);
        assert_eq!(
            err,
            format!("its platform_name_template reads {named}, which only a release run provides"),
            "{template}"
        );
    }

    // Every run variable a release scope holds is refused, bare, as a
    // default operand and in a condition.
    let run_vars: Vec<String> = ctx
        .template_vars()
        .all()
        .keys()
        .filter(|k| !PLATFORM_NAME_VARS.contains(&k.as_str()))
        .filter(|k| k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .cloned()
        .collect();
    for name in ["Version", "Tag", "ProjectName"] {
        assert!(
            run_vars.iter().any(|v| v == name),
            "{name} among {run_vars:?}"
        );
    }
    // Names a release scope holds outside the plain map, and the per-artifact
    // and libc variables no platform name is given.
    let mut every_run_var = run_vars;
    every_run_var
        .extend(["Var", "Env", "Libc", "ArtifactName", "ArtifactPath", "Now"].map(String::from));
    for name in &every_run_var {
        for template in [
            format!("myapp-{{{{ Os }}}}-{{{{ {name} }}}}"),
            format!(r#"myapp-{{{{ Os }}}}-{{{{ {name} | default(value="x") }}}}"#),
            format!("myapp-{{{{ Os }}}}{{% if {name} %}}-x{{% endif %}}"),
        ] {
            let err = static_published_names(&ctx.config, "demo", &with_template(&template))
                .expect_err(&template);
            assert!(
                err.contains(&format!("reads [{name}]")),
                "{template}: {err}"
            );
        }
    }

    // Every seeded variable, in every spelling, is probed.
    let every_seeded = PLATFORM_NAME_VARS
        .iter()
        .map(|v| format!("{{{{ {v} | default(value=\"_\") }}}}"))
        .collect::<Vec<_>>()
        .join("-");
    let template = format!(
        "myapp-{every_seeded}{{% if Arm64 %}}-arm{{% endif %}}{{{{ if .Amd64 }}}}-x{{{{ end }}}}"
    );
    let names = static_published_names(&ctx.config, "demo", &with_template(&template))
        .expect("every seeded variable renders outside a run");
    assert!(
        names.iter().any(|n| n.starts_with("myapp-darwin-")),
        "{names:?}"
    );
}

/// The per-target scope the release renders a platform name in seeds
/// exactly [`PLATFORM_NAME_VARS`] over the crate scope, so the probe admits
/// every variable the release gives the template and nothing else.
#[test]
fn the_platform_name_scope_seeds_exactly_the_variables_the_probe_admits() {
    use super::platform_render::{PLATFORM_NAME_VARS, platform_name_scope};
    use std::collections::BTreeSet;
    let base = anodizer_core::template::TemplateVars::new();
    let before: BTreeSet<String> = base.all().keys().cloned().collect();
    let want: BTreeSet<String> = PLATFORM_NAME_VARS.iter().map(|s| s.to_string()).collect();
    for target in [
        "x86_64-unknown-linux-gnu",
        "x86_64-unknown-linux-musl",
        "aarch64-apple-darwin",
        "x86_64-pc-windows-msvc",
        "i686-pc-windows-msvc",
        "armv7-unknown-linux-gnueabihf",
        "powerpc64le-unknown-linux-gnu",
        "riscv64gc-unknown-linux-gnu",
    ] {
        let Some(triple) = super::manifest::npm_triple(target) else {
            continue;
        };
        for amd64 in [None, Some("v3")] {
            let seeded = platform_name_scope(&base, target, amd64, &triple);
            let added: BTreeSet<String> = seeded
                .all()
                .keys()
                .filter(|k| !before.contains(*k))
                .cloned()
                .collect();
            assert_eq!(added, want, "{target} {amd64:?}");
        }
    }
}

/// npm.md's rollback paragraph names the variables and functions the probe
/// reads by, from the code's own lists.
#[test]
fn the_npm_page_names_the_variables_the_burn_probe_admits() {
    use super::platform_render::PLATFORM_NAME_VARS;
    let page = anodizer_core::test_helpers::docs_pages::read_docs_page("publish/npm.md");
    let flat = page.split_whitespace().collect::<Vec<_>>().join(" ");
    let listed = |after: &str| -> Vec<String> {
        let start = flat
            .find(after)
            .unwrap_or_else(|| panic!("npm.md holds {after:?}"))
            + after.len();
        let end = start + flat[start..].find(')').expect("the list closes");
        flat[start..end]
            .split('`')
            .skip(1)
            .step_by(2)
            .map(str::to_string)
            .collect()
    };
    assert_eq!(
        listed("the variables the release gives it per target ("),
        PLATFORM_NAME_VARS
    );
    assert_eq!(
        listed("calls a function that reads the environment, a file or the clock ("),
        super::static_names::RUN_STATE_FUNCTIONS
    );
}

/// An npm registry call that never answers is ended at its fixed limit,
/// with the stub's whole process tree, and the error names the call: the
/// rollback's `npm unpublish` is bounded by `NPM_REGISTRY_TIMEOUT`, which
/// the test shortens to half a second.
#[test]
#[serial_test::serial(path_env)]
fn an_npm_registry_call_past_its_limit_is_ended_and_named() {
    let ctx = TestContextBuilder::new().build();
    let registry = resolve_registry(&ctx, &npm_cfg()).expect("render");
    let tools = anodizer_core::test_helpers::fake_tool::FakeToolDir::new();
    tools.tool("npm").sleeps(30).install();
    let _path = tools.activate();
    let _short = anodizer_core::run::shorten_fixed_limits(std::time::Duration::from_millis(500));
    let tmp = tempfile::tempdir().unwrap();
    let log = anodizer_core::log::StageLogger::new("publish", anodizer_core::log::Verbosity::Quiet);
    let started = std::time::Instant::now();
    let err = super::publish::run_npm_unpublish("app", "1.0.0", tmp.path(), &registry, None, &log)
        .expect_err("an unpublish that never answers fails");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "the call was not ended at its limit: {:?}",
        started.elapsed()
    );
    let text = format!("{err:#}");
    assert!(
        text.starts_with("npm: invoke `npm unpublish` for app@1.0.0: "),
        "{text}"
    );
    assert!(
        text.ends_with("npm unpublish: child did not exit within 500ms; killed"),
        "{text}"
    );
}

#[test]
fn a_documentation_url_is_the_package_homepage_in_every_config_mode() {
    use anodizer_core::test_helpers::tag_families::{SCOPE_MODES, scope_mode_config};
    let tmp = tempfile::tempdir().unwrap();
    anodizer_core::test_helpers::cargo_fixture::write_manifest(
        &tmp.path().join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"1.0.0\"\n\
         documentation = \"https://docs.example/demo\"\n\
         repository = \"https://code.example/demo\"\n",
    );
    for mode in SCOPE_MODES {
        let mut config = scope_mode_config(mode, |_| {});
        config.populate_derived_metadata(tmp.path());
        let names: Vec<String> = config.crates.iter().map(|c| c.name.clone()).collect();
        let ctx = anodizer_core::context::Context::new(config, Default::default());
        for name in &names {
            let mut root = std::collections::BTreeMap::new();
            super::manifest::insert_common_metadata(&mut root, &ctx, &NpmConfig::default(), name);
            assert_eq!(
                root.get("homepage").and_then(|v| v.as_str()),
                Some("https://docs.example/demo"),
                "{mode}/{name}"
            );
        }
    }
}
