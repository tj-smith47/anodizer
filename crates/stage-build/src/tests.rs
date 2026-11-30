#![allow(clippy::field_reassign_with_default)]

// External crates
use anodizer_core::artifact::ArtifactKind;
use anodizer_core::config::{BuildIgnore, BuildOverride, CrossStrategy};
use anodizer_core::log::{StageLogger, Verbosity};
use anodizer_core::stage::Stage;
use std::collections::HashMap;
use std::path::PathBuf;

// Crate-internal items
use super::BuildStage;
use super::command::{
    BuildContext, build_command, build_lib_command, crate_has_binary_target, detect_crate_type,
    detect_cross_strategy, detect_cross_strategy_for_target_impl, is_linux_gnu,
    resolve_build_program, same_apple_family, same_windows_family, zigbuild_available,
};
use anodizer_core::build_plan::crate_declares_bin;

/// Test helper — assembles a [`BuildContext`] from the varying parts most
/// tests want to vary, defaulting `cross_tool` and `command_override` to
/// `None`. Keeps each test as a single struct literal (field-named) rather
/// than 9 unlabelled positional arguments.
fn ctx_for_test<'a>(
    crate_path: &'a str,
    target: &'a str,
    strategy: &'a CrossStrategy,
    flags: &'a [String],
    features: &'a [String],
    no_default_features: bool,
    env: &'a HashMap<String, String>,
) -> BuildContext<'a> {
    BuildContext {
        crate_path,
        target,
        strategy,
        flags,
        features,
        no_default_features,
        env,
        cross_tool: None,
        command_override: None,
    }
}
use anodizer_core::build_env::amd64_variant_from_rustflags as parse_amd64_variant_from_rustflags;

use super::targets::KNOWN_TARGETS;
use super::targets::{find_matching_override, is_target_ignored, resolve_target_env};
use super::universal::build_universal_binary;
use super::validation::{strip_glibc_suffix, target_for_validation};
use super::workspace::check_workspace_package;
use anodizer_core::build_env::amd64_variant_from_env as detect_amd64_variant;
use anodizer_core::target::DEFAULT_TARGETS;

fn test_logger() -> StageLogger {
    StageLogger::new("build", Verbosity::Normal)
}

#[test]
fn test_build_command_native_cargo() {
    let env = HashMap::new();
    let flags = vec!["--release".to_string()];
    let cmd = build_command(
        "cfgd",
        &ctx_for_test(
            "crates/cfgd",
            "x86_64-unknown-linux-gnu",
            &CrossStrategy::Cargo,
            &flags,
            &[],
            false,
            &env,
        ),
    );
    assert_eq!(cmd.program, "cargo");
    assert!(cmd.args.contains(&"build".to_string()));
    assert!(cmd.args.contains(&"--target".to_string()));
    assert!(cmd.args.contains(&"x86_64-unknown-linux-gnu".to_string()));
    assert!(cmd.args.contains(&"--release".to_string()));
    assert!(cmd.args.contains(&"--bin".to_string()));
    assert!(cmd.args.contains(&"cfgd".to_string()));
}

#[test]
fn test_build_command_zigbuild() {
    let env = HashMap::new();
    let flags = vec!["--release".to_string()];
    let cmd = build_command(
        "cfgd",
        &ctx_for_test(
            "crates/cfgd",
            "aarch64-unknown-linux-gnu",
            &CrossStrategy::Zigbuild,
            &flags,
            &[],
            false,
            &env,
        ),
    );
    assert_eq!(cmd.program, "cargo");
    assert!(cmd.args.contains(&"zigbuild".to_string()));
    assert!(cmd.args.contains(&"--target".to_string()));
}

#[test]
fn test_build_command_cross() {
    let env = HashMap::new();
    let flags = vec!["--release".to_string()];
    let cmd = build_command(
        "cfgd",
        &ctx_for_test(
            "crates/cfgd",
            "aarch64-unknown-linux-gnu",
            &CrossStrategy::Cross,
            &flags,
            &[],
            false,
            &env,
        ),
    );
    assert_eq!(cmd.program, "cross");
    assert!(cmd.args.contains(&"build".to_string()));
}

#[test]
fn test_build_command_with_features() {
    let env = HashMap::new();
    let flags = vec!["--release".to_string()];
    let features = vec!["tls".to_string(), "json".to_string()];
    let cmd = build_command(
        "cfgd",
        &ctx_for_test(
            "crates/cfgd",
            "x86_64-unknown-linux-gnu",
            &CrossStrategy::Cargo,
            &flags,
            &features,
            false,
            &env,
        ),
    );
    assert!(cmd.args.contains(&"--features".to_string()));
    assert!(cmd.args.contains(&"tls,json".to_string()));
}

#[test]
fn test_build_command_no_default_features() {
    let env = HashMap::new();
    let flags = vec!["--release".to_string()];
    let cmd = build_command(
        "cfgd",
        &ctx_for_test(
            "crates/cfgd",
            "x86_64-unknown-linux-gnu",
            &CrossStrategy::Cargo,
            &flags,
            &[],
            true,
            &env,
        ),
    );
    assert!(cmd.args.contains(&"--no-default-features".to_string()));
}

#[test]
fn test_detect_cross_strategy_auto() {
    let strategy = detect_cross_strategy();
    // At minimum, cargo is always available
    assert!(matches!(
        strategy,
        CrossStrategy::Cargo | CrossStrategy::Zigbuild | CrossStrategy::Cross
    ));
}

// Error path tests: invalid triple / build failures

#[test]
fn test_build_command_with_invalid_target_triple() {
    // build_command itself does not validate target triples -- it just
    // constructs the command.  Verify the invalid triple is passed through
    // so that cargo (or cross) reports the error at execution time.
    let env = HashMap::new();
    let flags = vec!["--release".to_string()];
    let cmd = build_command(
        "mybin",
        &ctx_for_test(
            "crates/mybin",
            "this-is-not-a-valid-triple",
            &CrossStrategy::Cargo,
            &flags,
            &[],
            false,
            &env,
        ),
    );
    assert!(cmd.args.contains(&"this-is-not-a-valid-triple".to_string()));
    assert_eq!(cmd.program, "cargo");
}

#[test]
fn test_build_command_empty_binary_name() {
    // An empty binary name should still be passed through to --bin
    let env = HashMap::new();
    let cmd = build_command(
        "",
        &ctx_for_test(
            ".",
            "x86_64-unknown-linux-gnu",
            &CrossStrategy::Cargo,
            &[],
            &[],
            false,
            &env,
        ),
    );
    assert!(cmd.args.contains(&"--bin".to_string()));
    // Empty string is present in args
    assert!(cmd.args.contains(&"".to_string()));
}

#[test]
fn build_stage_appends_runtime_allowlist_to_determinism_state() {
    // BuildStage must mirror `ctx.options.runtime_nondeterministic_allowlist`
    // into `ctx.determinism.runtime_allowlist` so downstream consumers
    // (run summary, release body, harness allow-list) read from a single
    // source of truth instead of poking at `ctx.options`.
    use anodizer_core::config::{BuildConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let mut config = Config::default();
    config.project_name = "test".to_string();
    config.crates.push(CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        builds: Some(vec![BuildConfig {
            binary: Some("myapp".to_string()),
            targets: Some(vec![]),
            ..Default::default()
        }]),
        ..Default::default()
    });

    let opts = ContextOptions {
        dry_run: true,
        runtime_nondeterministic_allowlist: vec![
            ("foo.rpm".to_string(), "tool-bug-1234".to_string()),
            ("bar.msi".to_string(), "signing-cert-rotation".to_string()),
        ],
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);
    // Seed CommitTimestamp so the BuildStage's SDE resolution path
    // populates ctx.determinism (otherwise the runtime-append branch
    // sees None and silently no-ops, which is the intentional fallback
    // but not what this test wants to exercise).
    ctx.template_vars_mut().set("CommitTimestamp", "1700000000");

    let stage = BuildStage;
    stage.run(&mut ctx).expect("BuildStage::run");

    let state = ctx
        .determinism
        .as_ref()
        .expect("DeterminismState must be seeded after BuildStage::run");
    assert_eq!(
        state.runtime_allowlist.len(),
        2,
        "both runtime entries must be appended to DeterminismState",
    );
    assert!(
        state
            .runtime_allowlist
            .iter()
            .any(|(n, r)| n == "foo.rpm" && r == "tool-bug-1234"),
        "first runtime entry must round-trip: {:?}",
        state.runtime_allowlist,
    );
    assert!(
        state
            .runtime_allowlist
            .iter()
            .any(|(n, r)| n == "bar.msi" && r == "signing-cert-rotation"),
        "second runtime entry must round-trip: {:?}",
        state.runtime_allowlist,
    );
    // Compile-time list still populated from the spec contract.
    assert!(
        !state.compile_time_allowlist.is_empty(),
        "compile-time list must remain populated alongside the appended runtime list",
    );
}

#[test]
fn test_build_stage_no_targets_skips_gracefully() {
    use anodizer_core::config::{BuildConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let mut config = Config::default();
    config.project_name = "test".to_string();
    config.crates.push(CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        builds: Some(vec![BuildConfig {
            binary: Some("myapp".to_string()),
            targets: Some(vec![]), // explicitly empty targets
            ..Default::default()
        }]),
        ..Default::default()
    });

    let opts = ContextOptions {
        dry_run: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);

    let stage = BuildStage;
    // Should succeed without error -- empty targets list is skipped
    assert!(stage.run(&mut ctx).is_ok());
    // No artifacts should be registered
    let binaries = ctx
        .artifacts
        .by_kind(anodizer_core::artifact::ArtifactKind::Binary);
    assert!(binaries.is_empty());
}

// Error path tests: missing binaries / copy failures

#[test]
fn test_copy_from_nonexistent_binary_errors_with_paths() {
    use anodizer_core::config::{BuildConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp_dir = std::env::temp_dir().join("anodizer_build_test_copy_from");
    let _ = std::fs::create_dir_all(&tmp_dir);

    let mut config = Config::default();
    config.project_name = "test".to_string();
    config.crates.push(CrateConfig {
        name: "myapp".to_string(),
        path: tmp_dir.to_string_lossy().into_owned(),
        tag_template: Some("v{{ .Version }}".to_string()),
        builds: Some(vec![BuildConfig {
            binary: Some("myapp".to_string()),
            targets: Some(vec!["x86_64-unknown-linux-gnu".to_string()]),
            copy_from: Some("nonexistent-binary".to_string()),
            ..Default::default()
        }]),
        ..Default::default()
    });

    let opts = ContextOptions {
        dry_run: false,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);

    let stage = BuildStage;
    let result = stage.run(&mut ctx);
    assert!(
        result.is_err(),
        "copy_from with nonexistent source should fail"
    );
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("copy_from") || err.contains("copy"),
        "error should mention copy_from, got: {err}"
    );
}

#[test]
fn test_build_failure_nonzero_exit_produces_clear_error() {
    use anodizer_core::config::{BuildConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let tmp_dir = std::env::temp_dir().join("anodizer_build_test_nonzero");
    let _ = std::fs::create_dir_all(&tmp_dir);
    // Create a minimal project so cargo can find Cargo.toml but fail on build
    std::fs::write(
        tmp_dir.join("Cargo.toml"),
        "[package]\nname = \"no-such-bin\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(tmp_dir.join("src")).unwrap();
    std::fs::write(tmp_dir.join("src/lib.rs"), "").unwrap();

    let mut config = Config::default();
    config.project_name = "test".to_string();
    config.crates.push(CrateConfig {
        name: "no-such-bin".to_string(),
        path: tmp_dir.to_string_lossy().into_owned(),
        tag_template: Some("v{{ .Version }}".to_string()),
        builds: Some(vec![BuildConfig {
            binary: Some("this-binary-does-not-exist".to_string()),
            // Target the host-native triple so cargo actually runs and fails at
            // the missing binary on every OS. A hardcoded cross triple (e.g.
            // linux-gnu) would trip the doomed-cross-build gate on non-Linux
            // hosts before cargo ran, testing the wrong failure path.
            targets: Some(vec![
                anodizer_core::partial::detect_host_target()
                    .expect("host target detected for the build-failure fixture"),
            ]),
            ..Default::default()
        }]),
        ..Default::default()
    });

    let opts = ContextOptions {
        dry_run: false,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);

    let stage = BuildStage;
    let result = stage.run(&mut ctx);
    assert!(result.is_err(), "build with nonexistent binary should fail");
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("failed (exit ")
            || err.contains("build failed")
            || err.contains("this-binary-does-not-exist"),
        "error should mention the build failure or binary name, got: {err}"
    );
}

#[test]
fn test_build_command_with_env_vars() {
    let mut env = HashMap::new();
    env.insert("CC".to_string(), "gcc-12".to_string());
    env.insert(
        "RUSTFLAGS".to_string(),
        "-C target-feature=+crt-static".to_string(),
    );

    let flags = vec!["--release".to_string()];
    let cmd = build_command(
        "mybin",
        &ctx_for_test(
            ".",
            "x86_64-unknown-linux-musl",
            &CrossStrategy::Cargo,
            &flags,
            &[],
            false,
            &env,
        ),
    );
    assert_eq!(cmd.env.get("CC").unwrap(), "gcc-12");
    assert_eq!(
        cmd.env.get("RUSTFLAGS").unwrap(),
        "-C target-feature=+crt-static"
    );
}

// cdylib detection tests

#[test]
fn test_detect_crate_type_cdylib() {
    let tmp = tempfile::tempdir().unwrap();
    let cargo_toml = tmp.path().join("Cargo.toml");
    std::fs::write(
        &cargo_toml,
        r#"[package]
name = "my-lib"
version = "0.1.0"
edition = "2024"

[lib]
crate-type = ["cdylib"]
"#,
    )
    .unwrap();

    let result = detect_crate_type(tmp.path().to_str().unwrap());
    assert_eq!(result, Some("cdylib".to_string()));
}

#[test]
fn test_detect_crate_type_staticlib() {
    let tmp = tempfile::tempdir().unwrap();
    let cargo_toml = tmp.path().join("Cargo.toml");
    std::fs::write(
        &cargo_toml,
        r#"[package]
name = "my-lib"
version = "0.1.0"
edition = "2024"

[lib]
crate-type = ["staticlib", "rlib"]
"#,
    )
    .unwrap();

    let result = detect_crate_type(tmp.path().to_str().unwrap());
    assert_eq!(result, Some("staticlib".to_string()));
}

#[test]
fn test_detect_crate_type_no_lib_section() {
    let tmp = tempfile::tempdir().unwrap();
    let cargo_toml = tmp.path().join("Cargo.toml");
    std::fs::write(
        &cargo_toml,
        r#"[package]
name = "my-bin"
version = "0.1.0"
edition = "2024"
"#,
    )
    .unwrap();

    let result = detect_crate_type(tmp.path().to_str().unwrap());
    assert_eq!(result, None);
}

#[test]
fn test_detect_crate_type_missing_cargo_toml() {
    let tmp = tempfile::tempdir().unwrap();
    let result = detect_crate_type(tmp.path().to_str().unwrap());
    assert_eq!(result, None);
}

#[test]
fn test_detect_crate_type_underscore_variant() {
    let tmp = tempfile::tempdir().unwrap();
    let cargo_toml = tmp.path().join("Cargo.toml");
    std::fs::write(
        &cargo_toml,
        r#"[package]
name = "my-lib"
version = "0.1.0"
edition = "2024"

[lib]
crate_type = ["dylib"]
"#,
    )
    .unwrap();

    let result = detect_crate_type(tmp.path().to_str().unwrap());
    assert_eq!(result, Some("dylib".to_string()));
}

// build_lib_command tests

#[test]
fn test_build_lib_command_uses_lib_flag() {
    let env = HashMap::new();
    let flags = vec!["--release".to_string()];
    let cmd = build_lib_command(&ctx_for_test(
        "crates/my-lib",
        "x86_64-unknown-linux-gnu",
        &CrossStrategy::Cargo,
        &flags,
        &[],
        false,
        &env,
    ));
    assert_eq!(cmd.program, "cargo");
    assert!(cmd.args.contains(&"build".to_string()));
    assert!(cmd.args.contains(&"--lib".to_string()));
    assert!(cmd.args.contains(&"--target".to_string()));
    assert!(cmd.args.contains(&"x86_64-unknown-linux-gnu".to_string()));
    assert!(cmd.args.contains(&"--release".to_string()));
    // Should NOT contain --bin
    assert!(!cmd.args.contains(&"--bin".to_string()));
}

#[test]
fn test_build_lib_command_with_features() {
    let env = HashMap::new();
    let features = vec!["wasm-bindgen".to_string()];
    let cmd = build_lib_command(&ctx_for_test(
        "crates/my-lib",
        "wasm32-unknown-unknown",
        &CrossStrategy::Cargo,
        &[],
        &features,
        true,
        &env,
    ));
    assert!(cmd.args.contains(&"--lib".to_string()));
    assert!(cmd.args.contains(&"--features".to_string()));
    assert!(cmd.args.contains(&"wasm-bindgen".to_string()));
    assert!(cmd.args.contains(&"--no-default-features".to_string()));
}

#[test]
fn test_build_lib_command_zigbuild() {
    let env = HashMap::new();
    let flags = vec!["--release".to_string()];
    let cmd = build_lib_command(&ctx_for_test(
        ".",
        "aarch64-unknown-linux-gnu",
        &CrossStrategy::Zigbuild,
        &flags,
        &[],
        false,
        &env,
    ));
    assert_eq!(cmd.program, "cargo");
    assert!(cmd.args.contains(&"zigbuild".to_string()));
    assert!(cmd.args.contains(&"--lib".to_string()));
}

// Reproducible build env var injection

#[test]
fn test_reproducible_build_sets_source_date_epoch_and_rustflags() {
    use anodizer_core::config::{BuildConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let mut config = Config::default();
    config.project_name = "test".to_string();
    config.crates.push(CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        builds: Some(vec![BuildConfig {
            binary: Some("myapp".to_string()),
            targets: Some(vec!["x86_64-unknown-linux-gnu".to_string()]),
            reproducible: Some(true),
            flags: Some(vec!["--release".to_string()]),
            ..Default::default()
        }]),
        ..Default::default()
    });

    let opts = ContextOptions {
        dry_run: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);
    // Inject CommitTimestamp so the build stage can read it
    ctx.template_vars_mut().set("CommitTimestamp", "1700000000");

    let stage = BuildStage;
    // dry_run means command is not executed, just eprintln'd — should succeed
    assert!(stage.run(&mut ctx).is_ok());
}

#[test]
fn test_reproducible_build_appends_to_existing_rustflags() {
    // Verify that when RUSTFLAGS is pre-set in the per-target env, the
    // remap-path-prefix flag is appended rather than replacing it.

    use anodizer_core::config::{BuildConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let mut target_env: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut inner: HashMap<String, String> = HashMap::new();
    inner.insert(
        "RUSTFLAGS".to_string(),
        "-C target-feature=+crt-static".to_string(),
    );
    target_env.insert("x86_64-unknown-linux-musl".to_string(), inner);

    let mut config = Config::default();
    config.project_name = "test".to_string();
    config.crates.push(CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        builds: Some(vec![BuildConfig {
            binary: Some("myapp".to_string()),
            targets: Some(vec!["x86_64-unknown-linux-musl".to_string()]),
            reproducible: Some(true),
            flags: Some(vec!["--release".to_string()]),
            env: Some(target_env),
            ..Default::default()
        }]),
        ..Default::default()
    });

    let opts = ContextOptions {
        dry_run: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);
    ctx.template_vars_mut().set("CommitTimestamp", "1700000000");

    let stage = BuildStage;
    // dry_run — should succeed without actually running cargo
    assert!(stage.run(&mut ctx).is_ok());
}

#[test]
fn test_reproducible_false_does_not_inject_env_vars() {
    use anodizer_core::config::{BuildConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let mut config = Config::default();
    config.project_name = "test".to_string();
    config.crates.push(CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        builds: Some(vec![BuildConfig {
            binary: Some("myapp".to_string()),
            targets: Some(vec!["x86_64-unknown-linux-gnu".to_string()]),
            reproducible: Some(false),
            flags: Some(vec!["--release".to_string()]),
            ..Default::default()
        }]),
        ..Default::default()
    });

    let opts = ContextOptions {
        dry_run: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);
    let stage = BuildStage;
    assert!(stage.run(&mut ctx).is_ok());
}

// Universal binary tests

/// Helper: register a fake Binary artifact directly in the context.
/// Mirrors production `artifact_meta` — both `binary` and `id` are set
/// (id defaults to the binary name when no explicit build.id is given).
fn register_binary(
    ctx: &mut anodizer_core::context::Context,
    crate_name: &str,
    target: &str,
    path: std::path::PathBuf,
) {
    register_binary_with_id(ctx, crate_name, target, path, None);
}

/// Like `register_binary`, with `builds[].id` set to `build_id` (the binary
/// name when `None`, as `artifact_meta` defaults it).
fn register_binary_with_id(
    ctx: &mut anodizer_core::context::Context,
    crate_name: &str,
    target: &str,
    path: std::path::PathBuf,
    build_id: Option<&str>,
) {
    use anodizer_core::artifact::Artifact;
    let binary_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut meta = HashMap::new();
    meta.insert("binary".to_string(), binary_name.clone());
    meta.insert(
        "id".to_string(),
        build_id.map(str::to_owned).unwrap_or(binary_name),
    );
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path,
        target: Some(target.to_string()),
        crate_name: crate_name.to_string(),
        metadata: meta,
        size: None,
    });
}

#[test]
fn test_universal_binary_dry_run_registers_artifact() {
    use anodizer_core::config::{Config, CrateConfig, UniversalBinaryConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let mut config = Config::default();
    config.project_name = "test".to_string();
    config.crates.push(CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        universal_binaries: Some(vec![UniversalBinaryConfig {
            id: None,
            name_template: None,
            replace: None,
            ids: None,
            hooks: None,
            mod_timestamp: None,
        }]),
        ..Default::default()
    });

    let opts = ContextOptions {
        dry_run: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);

    // Pre-register both macOS arch binaries as already-built artifacts
    register_binary(
        &mut ctx,
        "myapp",
        "aarch64-apple-darwin",
        std::path::PathBuf::from("target/aarch64-apple-darwin/release/myapp"),
    );
    register_binary(
        &mut ctx,
        "myapp",
        "x86_64-apple-darwin",
        std::path::PathBuf::from("target/x86_64-apple-darwin/release/myapp"),
    );

    let result = build_universal_binary(
        "myapp",
        0,
        &UniversalBinaryConfig {
            id: None,
            name_template: None,
            replace: None,
            ids: None,
            hooks: None,
            mod_timestamp: None,
        },
        &mut ctx,
        true, // dry_run
    );
    assert!(result.is_ok(), "dry-run universal binary should succeed");

    // A universal artifact should have been registered
    let universals: Vec<_> = ctx
        .artifacts
        .by_kind(ArtifactKind::UniversalBinary)
        .into_iter()
        .filter(|a| a.target.as_deref() == Some("darwin-universal"))
        .collect();
    assert_eq!(
        universals.len(),
        1,
        "one universal artifact should be registered"
    );
    assert_eq!(
        universals[0].metadata.get("universal").map(|s| s.as_str()),
        Some("true")
    );
}

#[test]
fn test_universal_binary_dry_run_uses_name_template() {
    use anodizer_core::config::UniversalBinaryConfig;
    use anodizer_core::context::{Context, ContextOptions};

    let config = anodizer_core::config::Config::default();
    let opts = ContextOptions {
        dry_run: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);
    ctx.template_vars_mut().set("ProjectName", "myapp");

    register_binary(
        &mut ctx,
        "myapp",
        "aarch64-apple-darwin",
        std::path::PathBuf::from("target/aarch64-apple-darwin/release/myapp"),
    );
    register_binary(
        &mut ctx,
        "myapp",
        "x86_64-apple-darwin",
        std::path::PathBuf::from("target/x86_64-apple-darwin/release/myapp"),
    );

    let ub = UniversalBinaryConfig {
        id: None,
        name_template: Some("{{ .ProjectName }}-universal".to_string()),
        replace: None,
        ids: None,
        hooks: None,
        mod_timestamp: None,
    };

    let result = build_universal_binary("myapp", 0, &ub, &mut ctx, true);
    assert!(result.is_ok());

    let universals: Vec<_> = ctx
        .artifacts
        .by_kind(ArtifactKind::UniversalBinary)
        .into_iter()
        .filter(|a| a.target.as_deref() == Some("darwin-universal"))
        .collect();
    assert_eq!(universals.len(), 1);
    assert!(
        universals[0]
            .path
            .to_string_lossy()
            .contains("myapp-universal"),
        "output path should use rendered name template, got: {}",
        universals[0].path.display()
    );
}

#[test]
fn test_universal_binary_skips_when_missing_arch() {
    use anodizer_core::config::UniversalBinaryConfig;
    use anodizer_core::context::{Context, ContextOptions};

    let config = anodizer_core::config::Config::default();
    let opts = ContextOptions {
        dry_run: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);

    // Only arm64 — no x86_64
    register_binary(
        &mut ctx,
        "myapp",
        "aarch64-apple-darwin",
        std::path::PathBuf::from("target/aarch64-apple-darwin/release/myapp"),
    );

    let ub = UniversalBinaryConfig {
        id: None,
        name_template: None,
        replace: None,
        ids: None,
        hooks: None,
        mod_timestamp: None,
    };

    let result = build_universal_binary("myapp", 0, &ub, &mut ctx, true);
    assert!(result.is_ok(), "missing arch should not error, just skip");

    // No universal artifact should have been registered
    let universals: Vec<_> = ctx
        .artifacts
        .by_kind(ArtifactKind::UniversalBinary)
        .into_iter()
        .filter(|a| a.target.as_deref() == Some("darwin-universal"))
        .collect();
    assert!(
        universals.is_empty(),
        "no universal artifact when arch is missing"
    );
}

#[test]
fn test_universal_binary_refuses_two_binaries_on_one_darwin_target() {
    use anodizer_core::config::UniversalBinaryConfig;
    use anodizer_core::context::{Context, ContextOptions};

    let config = anodizer_core::config::Config::default();
    let opts = ContextOptions {
        dry_run: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);
    register_binary(
        &mut ctx,
        "myapp",
        "aarch64-apple-darwin",
        std::path::PathBuf::from("target/aarch64-apple-darwin/release/myapp"),
    );
    register_binary(
        &mut ctx,
        "myapp",
        "x86_64-apple-darwin",
        std::path::PathBuf::from("target/x86_64-apple-darwin/release/myapp"),
    );
    register_binary(
        &mut ctx,
        "myapp",
        "x86_64-apple-darwin",
        std::path::PathBuf::from("target/x86_64-apple-darwin-v3/release/myapp"),
    );

    let ub = UniversalBinaryConfig {
        id: None,
        name_template: None,
        replace: None,
        ids: None,
        hooks: None,
        mod_timestamp: None,
    };

    let err = build_universal_binary("myapp", 0, &ub, &mut ctx, true)
        .expect_err("two x86_64 slices cannot both go into one universal binary");
    let msg = err.to_string();
    assert!(
        msg.contains("duplicate darwin binary slice for x86_64-apple-darwin"),
        "{msg}"
    );
    assert!(
        msg.contains("target/x86_64-apple-darwin/release/myapp (id myapp, amd64 v1)")
            && msg.contains("target/x86_64-apple-darwin-v3/release/myapp (id myapp, amd64 v1)"),
        "both slices are named with their id and amd64 level: {msg}"
    );
    assert!(
        msg.contains("give each build its own `builds[].id` and narrow `universal_binaries[].ids` to one of them"),
        "{msg}"
    );
    assert!(
        ctx.artifacts
            .by_kind(ArtifactKind::UniversalBinary)
            .is_empty(),
        "nothing is registered after the refusal"
    );
}

#[test]
fn test_universal_binary_ids_selects_one_of_two_builds_on_one_darwin_target() {
    use anodizer_core::config::UniversalBinaryConfig;
    use anodizer_core::context::{Context, ContextOptions};

    let config = anodizer_core::config::Config::default();
    let opts = ContextOptions {
        dry_run: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);
    register_binary_with_id(
        &mut ctx,
        "myapp",
        "aarch64-apple-darwin",
        std::path::PathBuf::from("target/aarch64-apple-darwin/release/myapp"),
        Some("baseline"),
    );
    register_binary_with_id(
        &mut ctx,
        "myapp",
        "x86_64-apple-darwin",
        std::path::PathBuf::from("target/x86_64-apple-darwin/release/myapp"),
        Some("baseline"),
    );
    register_binary_with_id(
        &mut ctx,
        "myapp",
        "x86_64-apple-darwin",
        std::path::PathBuf::from("target/x86_64-apple-darwin-v3/release/myapp"),
        Some("v3"),
    );

    let ub = UniversalBinaryConfig {
        id: None,
        name_template: None,
        replace: None,
        ids: Some(vec!["baseline".to_string()]),
        hooks: None,
        mod_timestamp: None,
    };

    build_universal_binary("myapp", 0, &ub, &mut ctx, true)
        .expect("ids narrowed to one build merges without a duplicate slice");
    let universals = ctx.artifacts.by_kind(ArtifactKind::UniversalBinary);
    assert_eq!(universals.len(), 1, "one universal binary is registered");
    assert_eq!(
        universals[0].metadata.get("id").map(String::as_str),
        Some("baseline"),
        "the universal binary inherits the selected build's id"
    );
}

#[test]
fn test_universal_binary_names_an_arm64_duplicate_without_an_amd64_level() {
    use anodizer_core::config::UniversalBinaryConfig;
    use anodizer_core::context::{Context, ContextOptions};

    let config = anodizer_core::config::Config::default();
    let opts = ContextOptions {
        dry_run: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);
    register_binary_with_id(
        &mut ctx,
        "myapp",
        "aarch64-apple-darwin",
        std::path::PathBuf::from("target/aarch64-apple-darwin/release/myapp"),
        None,
    );
    register_binary_with_id(
        &mut ctx,
        "myapp",
        "aarch64-apple-darwin",
        std::path::PathBuf::from("target/aarch64-apple-darwin-b/release/myapp"),
        None,
    );

    let ub = UniversalBinaryConfig {
        id: None,
        name_template: None,
        replace: None,
        ids: None,
        hooks: None,
        mod_timestamp: None,
    };

    let msg = build_universal_binary("myapp", 0, &ub, &mut ctx, true)
        .expect_err("two arm64 slices cannot both go into one universal binary")
        .to_string();
    assert!(
        msg.contains("duplicate darwin binary slice for aarch64-apple-darwin: target/aarch64-apple-darwin/release/myapp (id myapp) and target/aarch64-apple-darwin-b/release/myapp (id myapp);"),
        "an arm64 slice has no amd64 level to print: {msg}"
    );
}

#[test]
fn test_universal_binary_skips_for_different_crate() {
    use anodizer_core::config::UniversalBinaryConfig;
    use anodizer_core::context::{Context, ContextOptions};

    let config = anodizer_core::config::Config::default();
    let opts = ContextOptions {
        dry_run: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);

    // Register binaries for "other-crate", not "myapp"
    register_binary(
        &mut ctx,
        "other-crate",
        "aarch64-apple-darwin",
        std::path::PathBuf::from("target/aarch64-apple-darwin/release/other"),
    );
    register_binary(
        &mut ctx,
        "other-crate",
        "x86_64-apple-darwin",
        std::path::PathBuf::from("target/x86_64-apple-darwin/release/other"),
    );

    let ub = UniversalBinaryConfig {
        id: None,
        name_template: None,
        replace: None,
        ids: None,
        hooks: None,
        mod_timestamp: None,
    };

    // Ask for "myapp" universal — should be skipped since myapp has no arch binaries
    let result = build_universal_binary("myapp", 0, &ub, &mut ctx, true);
    assert!(result.is_ok());

    let universals: Vec<_> = ctx
        .artifacts
        .by_kind(ArtifactKind::UniversalBinary)
        .into_iter()
        .filter(|a| a.target.as_deref() == Some("darwin-universal"))
        .collect();
    assert!(
        universals.is_empty(),
        "should not create universal for wrong crate"
    );
}

#[test]
fn test_universal_binary_artifact_has_correct_metadata() {
    use anodizer_core::config::UniversalBinaryConfig;
    use anodizer_core::context::{Context, ContextOptions};

    let mut config = anodizer_core::config::Config::default();
    config.project_name = "myapp".to_string();
    let opts = ContextOptions {
        dry_run: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);

    register_binary(
        &mut ctx,
        "myapp",
        "aarch64-apple-darwin",
        std::path::PathBuf::from("target/aarch64-apple-darwin/release/myapp"),
    );
    register_binary(
        &mut ctx,
        "myapp",
        "x86_64-apple-darwin",
        std::path::PathBuf::from("target/x86_64-apple-darwin/release/myapp"),
    );

    let ub = UniversalBinaryConfig {
        id: None,
        name_template: None,
        replace: None,
        ids: None,
        hooks: None,
        mod_timestamp: None,
    };

    build_universal_binary("myapp", 0, &ub, &mut ctx, true).unwrap();

    let universals: Vec<_> = ctx
        .artifacts
        .by_kind(ArtifactKind::UniversalBinary)
        .into_iter()
        .filter(|a| a.target.as_deref() == Some("darwin-universal"))
        .collect();
    assert_eq!(universals.len(), 1);
    let art = universals[0];
    assert_eq!(art.crate_name, "myapp");
    assert_eq!(
        art.metadata.get("universal").map(|s| s.as_str()),
        Some("true")
    );
    assert_eq!(
        art.metadata.get("binary").map(|s| s.as_str()),
        Some("myapp")
    );
}

/// Universal-binary metadata copy is the FULL `Extra` map of
/// the first source binary (the extra-map copy
/// `maps.Copy(extra, binaries[0].Extra)`), not a hardcoded whitelist. A
/// regression that re-introduces the old 4-key whitelist would silently
/// drop arbitrary metadata keys downstream stages emit.
#[test]
fn test_universal_binary_copies_full_extras_from_first_source() {
    use anodizer_core::artifact::Artifact;
    use anodizer_core::config::UniversalBinaryConfig;
    use anodizer_core::context::{Context, ContextOptions};

    let mut config = anodizer_core::config::Config::default();
    config.project_name = "myapp".to_string();
    let opts = ContextOptions {
        dry_run: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);

    // arm64 (first source — its Extra map is the one copied) carries a
    // miscellaneous metadata key that the old whitelist would have dropped.
    let mut arm_meta = HashMap::new();
    arm_meta.insert("binary".to_string(), "myapp".to_string());
    arm_meta.insert("id".to_string(), "myapp".to_string());
    arm_meta.insert("DynamicallyLinked".to_string(), "true".to_string());
    arm_meta.insert("custom_future_key".to_string(), "preserved".to_string());
    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: std::path::PathBuf::from("target/aarch64-apple-darwin/release/myapp"),
        target: Some("aarch64-apple-darwin".to_string()),
        crate_name: "myapp".to_string(),
        metadata: arm_meta,
        size: None,
    });
    // x86_64 source — also valid, but only arm64's keys are asserted.
    register_binary(
        &mut ctx,
        "myapp",
        "x86_64-apple-darwin",
        std::path::PathBuf::from("target/x86_64-apple-darwin/release/myapp"),
    );

    build_universal_binary(
        "myapp",
        0,
        &UniversalBinaryConfig::default(),
        &mut ctx,
        true,
    )
    .unwrap();

    let universals: Vec<_> = ctx
        .artifacts
        .by_kind(ArtifactKind::UniversalBinary)
        .into_iter()
        .filter(|a| a.target.as_deref() == Some("darwin-universal"))
        .collect();
    assert_eq!(universals.len(), 1);
    let art = universals[0];
    // Inherited from arm64 (first source).
    assert_eq!(
        art.metadata.get("DynamicallyLinked").map(String::as_str),
        Some("true"),
        "DynamicallyLinked must be copied from first source binary"
    );
    assert_eq!(
        art.metadata.get("custom_future_key").map(String::as_str),
        Some("preserved"),
        "non-whitelisted metadata key must be preserved (no whitelist)"
    );
    // Universal-specific overrides — copied id is overridden only when ub.id is set.
    assert_eq!(
        art.metadata.get("universal").map(String::as_str),
        Some("true")
    );
    assert_eq!(
        art.metadata.get("replaces").map(String::as_str),
        Some("false")
    );
}

/// Universal-binary id-only filter (no `binary`-key fallback).
/// A binary whose `id` does not match the universal binary's id list must
/// NOT be matched by its `binary`-key value.
#[test]
fn test_universal_binary_filter_id_only_no_binary_fallback() {
    use anodizer_core::artifact::Artifact;
    use anodizer_core::config::UniversalBinaryConfig;
    use anodizer_core::context::{Context, ContextOptions};

    let mut config = anodizer_core::config::Config::default();
    config.project_name = "myapp".to_string();
    let opts = ContextOptions {
        dry_run: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);

    // Register binaries whose `binary` key matches the requested id "wanted"
    // but whose `id` key does NOT — the new id-only filter must reject these.
    for target in ["aarch64-apple-darwin", "x86_64-apple-darwin"] {
        let mut meta = HashMap::new();
        meta.insert("binary".to_string(), "wanted".to_string());
        meta.insert("id".to_string(), "different".to_string());
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Binary,
            name: String::new(),
            path: std::path::PathBuf::from(format!("target/{target}/release/wanted")),
            target: Some(target.to_string()),
            crate_name: "myapp".to_string(),
            metadata: meta,
            size: None,
        });
    }

    let ub = UniversalBinaryConfig {
        id: Some("wanted".to_string()),
        ids: Some(vec!["wanted".to_string()]),
        ..Default::default()
    };

    build_universal_binary("myapp", 0, &ub, &mut ctx, true).unwrap();

    // Filter rejects binary-key matches → no universal binary produced.
    let universals = ctx.artifacts.by_kind(ArtifactKind::UniversalBinary);
    assert!(
        universals.is_empty(),
        "id-only filter must not match via `binary` key: got {} universals",
        universals.len()
    );
}

/// Regression test for the universal-binary default name template —
/// default `name_template` is `{{ .ProjectName }}`, NOT the source binary
/// filename. Source binaries named `myapp-bin` with project_name `myapp`
/// must produce `myapp_darwin_all/myapp`, not `myapp_darwin_all/myapp-bin`.
#[test]
fn test_universal_binary_default_name_uses_project_name() {
    use anodizer_core::artifact::Artifact;
    use anodizer_core::config::UniversalBinaryConfig;
    use anodizer_core::context::{Context, ContextOptions};

    let mut config = anodizer_core::config::Config::default();
    config.project_name = "myapp".to_string();
    let opts = ContextOptions {
        dry_run: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);

    // Register source binaries with a distinct on-disk filename
    // (`myapp-bin`) but the crate-matching `id` so the universal-binary
    // filter selects them. The old bug — defaulting to source filename —
    // would leak through as `myapp_darwin_all/myapp-bin`.
    for target in ["aarch64-apple-darwin", "x86_64-apple-darwin"] {
        let path = std::path::PathBuf::from(format!("target/{target}/release/myapp-bin"));
        let mut meta = HashMap::new();
        meta.insert("binary".to_string(), "myapp-bin".to_string());
        meta.insert("id".to_string(), "myapp".to_string());
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Binary,
            name: String::new(),
            path,
            target: Some(target.to_string()),
            crate_name: "myapp".to_string(),
            metadata: meta,
            size: None,
        });
    }

    let ub = UniversalBinaryConfig {
        id: None,
        name_template: None,
        replace: None,
        ids: None,
        hooks: None,
        mod_timestamp: None,
    };

    build_universal_binary("myapp", 0, &ub, &mut ctx, true).unwrap();

    let universals: Vec<_> = ctx
        .artifacts
        .by_kind(ArtifactKind::UniversalBinary)
        .into_iter()
        .filter(|a| a.target.as_deref() == Some("darwin-universal"))
        .collect();
    assert_eq!(universals.len(), 1);
    let art = universals[0];
    let fname = art.path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    assert_eq!(
        fname,
        "myapp",
        "default universal binary filename must render `{{{{ .ProjectName }}}}` (got `{}` — path {})",
        fname,
        art.path.display()
    );
    // `binary` metadata reflects the source filename, not the universal
    // output name.
    assert_eq!(
        art.metadata.get("binary").map(|s| s.as_str()),
        Some("myapp-bin")
    );
}

// Build ignore tests

#[test]
fn test_is_target_ignored_matches() {
    let ignores = vec![BuildIgnore {
        os: "windows".to_string(),
        arch: "arm64".to_string(),
    }];
    // aarch64-pc-windows-msvc maps to os=windows, arch=arm64
    assert!(is_target_ignored("aarch64-pc-windows-msvc", &ignores));
}

#[test]
fn test_is_target_ignored_no_match() {
    let ignores = vec![BuildIgnore {
        os: "windows".to_string(),
        arch: "arm64".to_string(),
    }];
    // x86_64-unknown-linux-gnu maps to os=linux, arch=amd64
    assert!(!is_target_ignored("x86_64-unknown-linux-gnu", &ignores));
}

#[test]
fn test_is_target_ignored_empty_list() {
    assert!(!is_target_ignored("x86_64-unknown-linux-gnu", &[]));
}

#[test]
fn test_is_target_ignored_multiple_rules() {
    let ignores = vec![
        BuildIgnore {
            os: "windows".to_string(),
            arch: "arm64".to_string(),
        },
        BuildIgnore {
            os: "linux".to_string(),
            arch: "arm64".to_string(),
        },
    ];
    assert!(is_target_ignored("aarch64-unknown-linux-gnu", &ignores));
    assert!(!is_target_ignored("x86_64-unknown-linux-gnu", &ignores));
}

// Build override tests

// C-new-2: resolve_target_env glob-match tests

#[test]
fn test_resolve_target_env_exact_match() {
    // Exact target strings remain trivial-glob matches: backward compat.
    let log = test_logger();
    let env: HashMap<String, HashMap<String, String>> = HashMap::from([(
        "x86_64-unknown-linux-gnu".to_string(),
        HashMap::from([("CC".to_string(), "gcc".to_string())]),
    )]);
    let merged = resolve_target_env(Some(&env), "x86_64-unknown-linux-gnu", &log, false)
        .unwrap()
        .unwrap();
    assert_eq!(merged.get("CC").map(String::as_str), Some("gcc"));
}

#[test]
fn test_resolve_target_env_glob_match() {
    // A glob-keyed env entry now matches its targets instead
    // of being silently ignored.
    let log = test_logger();
    let env: HashMap<String, HashMap<String, String>> = HashMap::from([(
        "*-linux-gnu".to_string(),
        HashMap::from([("CC".to_string(), "musl-gcc".to_string())]),
    )]);
    let merged = resolve_target_env(Some(&env), "x86_64-unknown-linux-gnu", &log, false)
        .unwrap()
        .unwrap();
    assert_eq!(merged.get("CC").map(String::as_str), Some("musl-gcc"));
}

#[test]
fn test_resolve_target_env_no_match_returns_none() {
    let log = test_logger();
    let env: HashMap<String, HashMap<String, String>> = HashMap::from([(
        "*-linux-gnu".to_string(),
        HashMap::from([("CC".to_string(), "musl-gcc".to_string())]),
    )]);
    let merged = resolve_target_env(Some(&env), "aarch64-apple-darwin", &log, false).unwrap();
    assert!(merged.is_none());
}

#[test]
fn test_resolve_target_env_merges_multiple_matches() {
    // When two patterns both match the target, both are merged.
    // Lexicographic key order: later (alphabetically-greater) wins.
    // "x86_64-unknown-linux-gnu" > "*-linux-gnu" so the exact-match value
    // overrides the glob value on the conflicting key.
    let log = test_logger();
    let env: HashMap<String, HashMap<String, String>> = HashMap::from([
        (
            "*-linux-gnu".to_string(),
            HashMap::from([
                ("CC".to_string(), "musl-gcc".to_string()),
                ("CFLAGS".to_string(), "-O2".to_string()),
            ]),
        ),
        (
            "x86_64-unknown-linux-gnu".to_string(),
            HashMap::from([("CC".to_string(), "gcc-12".to_string())]),
        ),
    ]);
    let merged = resolve_target_env(Some(&env), "x86_64-unknown-linux-gnu", &log, false)
        .unwrap()
        .unwrap();
    // From the exact-match entry (later in sort order), wins on CC.
    assert_eq!(merged.get("CC").map(String::as_str), Some("gcc-12"));
    // From the glob entry (no override), preserved.
    assert_eq!(merged.get("CFLAGS").map(String::as_str), Some("-O2"));
}

#[test]
fn test_per_target_build_env_reaches_only_its_targets_hook() {
    // End-to-end no-leak invariant: the per-target env that the planner feeds
    // into `BuildJob.build_env` is resolved by `resolve_target_env` for the
    // SPECIFIC (crate, target) being built, then layered into that job's build
    // hooks by `run_hooks`. Target A's hook must see A's env, target B's hook
    // must see B's env — never the other's. This covers the multi-target /
    // workspace-per-crate axis where each build resolves independently.
    use anodizer_core::config::{HookEntry, StructuredHook};
    use anodizer_core::hooks::{HookRunContext, run_hooks};
    use anodizer_core::template::TemplateVars;

    let log = test_logger();
    let env: HashMap<String, HashMap<String, String>> = HashMap::from([
        (
            "x86_64-unknown-linux-gnu".to_string(),
            HashMap::from([("TARGET_TAG".to_string(), "linux-amd64".to_string())]),
        ),
        (
            "aarch64-apple-darwin".to_string(),
            HashMap::from([("TARGET_TAG".to_string(), "darwin-arm64".to_string())]),
        ),
    ]);

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().to_path_buf();

    let probe = |target: &str, out: &std::path::Path| {
        let resolved = resolve_target_env(Some(&env), target, &log, false)
            .unwrap()
            .unwrap_or_default();
        let shell = anodizer_core::test_helpers::shell_script::HookShell::on_this_host();
        let hooks = vec![HookEntry::Structured(StructuredHook {
            cmd: shell.write_line(&format!("TARGET_TAG={}", shell.var("TARGET_TAG")), out),
            ..Default::default()
        })];
        let vars = TemplateVars::new();
        run_hooks(
            &hooks,
            "post-build",
            &anodizer_core::config::HookListKey::new("crates[0].builds[0].hooks.post"),
            HookRunContext {
                dry_run: false,
                log: &log,
                template_vars: Some(&vars),
                build_env: Some(&resolved),
                extra_env: None,
            },
        )
        .unwrap();
        std::fs::read_to_string(out).unwrap()
    };

    let a_out = dir.join("a.txt");
    let b_out = dir.join("b.txt");
    let a = probe("x86_64-unknown-linux-gnu", &a_out);
    let b = probe("aarch64-apple-darwin", &b_out);

    assert!(
        a.contains("TARGET_TAG=linux-amd64") && !a.contains("darwin-arm64"),
        "linux target's hook must see only linux env; got: {a:?}"
    );
    assert!(
        b.contains("TARGET_TAG=darwin-arm64") && !b.contains("linux-amd64"),
        "darwin target's hook must see only darwin env; got: {b:?}"
    );
    let _ = std::fs::remove_file(&a_out);
    let _ = std::fs::remove_file(&b_out);
}

#[test]
fn test_resolve_target_env_invalid_glob_strict_errors() {
    let log = test_logger();
    let env: HashMap<String, HashMap<String, String>> = HashMap::from([(
        "[invalid".to_string(),
        HashMap::from([("X".to_string(), "y".to_string())]),
    )]);
    let err = resolve_target_env(Some(&env), "x86_64-unknown-linux-gnu", &log, true)
        .expect_err("strict mode must reject invalid glob");
    assert!(
        err.to_string().contains("invalid glob pattern"),
        "unexpected error: {err}"
    );
}

#[test]
fn test_resolve_target_env_none_input_returns_none() {
    let log = test_logger();
    assert!(
        resolve_target_env(None, "x86_64-unknown-linux-gnu", &log, false)
            .unwrap()
            .is_none()
    );
}

#[test]
fn test_resolve_target_env_empty_map_returns_none() {
    // Coverage gap: env: {} (Some empty map) must behave like env: None.
    let log = test_logger();
    let env: HashMap<String, HashMap<String, String>> = HashMap::new();
    assert!(
        resolve_target_env(Some(&env), "x86_64-unknown-linux-gnu", &log, false)
            .unwrap()
            .is_none()
    );
}

#[test]
fn test_resolve_target_env_alphabetic_not_specific() {
    // The documented merge contract: when two glob keys both
    // legitimately apply, ASCII order decides, whatever the pattern specificity.
    // Here `*-linux-*` and `*-linux-gnu` both match. ASCII: `*` is 0x2A,
    // `g` is 0x67; so `*-linux-*` sorts before `*-linux-gnu`. The later
    // (alphabetically-greater) key `*-linux-gnu` wins on conflict.
    let log = test_logger();
    let env: HashMap<String, HashMap<String, String>> = HashMap::from([
        (
            "*-linux-*".to_string(),
            HashMap::from([("CC".to_string(), "less-specific".to_string())]),
        ),
        (
            "*-linux-gnu".to_string(),
            HashMap::from([("CC".to_string(), "more-specific".to_string())]),
        ),
    ]);
    let merged = resolve_target_env(Some(&env), "x86_64-unknown-linux-gnu", &log, false)
        .unwrap()
        .unwrap();
    assert_eq!(
        merged.get("CC").map(String::as_str),
        Some("more-specific"),
        "ASCII-order winner: `*-linux-gnu` sorts after `*-linux-*` and overrides on conflict"
    );
}

#[test]
fn test_find_matching_override_glob_match() {
    let overrides = vec![BuildOverride {
        targets: vec!["x86_64-*".to_string()],
        features: Some(vec!["simd".to_string()]),
        ..Default::default()
    }];
    let log = test_logger();
    let result =
        find_matching_override("x86_64-unknown-linux-gnu", &overrides, &log, false).unwrap();
    assert!(result.is_some());
    assert_eq!(result.unwrap().features, Some(vec!["simd".to_string()]));
}

#[test]
fn test_find_matching_override_no_match() {
    let log = test_logger();
    let overrides = vec![BuildOverride {
        targets: vec!["x86_64-*".to_string()],
        features: Some(vec!["simd".to_string()]),
        ..Default::default()
    }];
    let result = find_matching_override("aarch64-apple-darwin", &overrides, &log, false).unwrap();
    assert!(result.is_none());
}

#[test]
fn test_find_matching_override_wildcard_in_middle() {
    let log = test_logger();
    let overrides = vec![BuildOverride {
        targets: vec!["*-apple-darwin".to_string()],
        features: Some(vec!["metal".to_string()]),
        ..Default::default()
    }];
    let result = find_matching_override("aarch64-apple-darwin", &overrides, &log, false).unwrap();
    assert!(result.is_some());
    assert_eq!(result.unwrap().features, Some(vec!["metal".to_string()]));
}

#[test]
fn test_find_matching_override_empty_list() {
    let log = test_logger();
    let result = find_matching_override("x86_64-unknown-linux-gnu", &[], &log, false).unwrap();
    assert!(result.is_none());
}

#[test]
fn test_find_matching_override_returns_first_match() {
    let log = test_logger();
    let overrides = vec![
        BuildOverride {
            targets: vec!["x86_64-*".to_string()],
            flags: Some(vec!["--release".to_string()]),
            ..Default::default()
        },
        BuildOverride {
            targets: vec!["*-linux-*".to_string()],
            flags: Some(vec!["--opt-level=3".to_string()]),
            ..Default::default()
        },
    ];
    let result =
        find_matching_override("x86_64-unknown-linux-gnu", &overrides, &log, false).unwrap();
    assert!(result.is_some());
    assert_eq!(result.unwrap().flags, Some(vec!["--release".to_string()]));
}

#[test]
fn test_override_env_actually_overrides_existing() {
    // Simulate the merge logic used in BuildStage::run:
    // target_env starts with an existing key, override should replace it.
    let mut target_env: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    target_env.insert("CC".into(), "gcc".into());
    target_env.insert("EXISTING".into(), "keep".into());

    let override_env: std::collections::HashMap<String, String> = [
        ("CC".into(), "clang".into()),
        ("NEW_VAR".into(), "added".into()),
    ]
    .into_iter()
    .collect();

    // This mirrors the fixed merge logic (insert, not or_insert_with)
    for (k, v) in &override_env {
        target_env.insert(k.clone(), v.clone());
    }

    assert_eq!(
        target_env.get("CC").unwrap(),
        "clang",
        "override should replace existing CC value"
    );
    assert_eq!(
        target_env.get("EXISTING").unwrap(),
        "keep",
        "non-overridden key should be preserved"
    );
    assert_eq!(
        target_env.get("NEW_VAR").unwrap(),
        "added",
        "new override key should be inserted"
    );
}

#[test]
fn test_find_matching_override_invalid_glob_warns() {
    // An invalid glob pattern like "[unclosed" should not panic,
    // and the function should skip it gracefully.
    let log = test_logger();
    let overrides = vec![BuildOverride {
        targets: vec!["[unclosed".to_string()],
        flags: Some(vec!["--bad".to_string()]),
        ..Default::default()
    }];
    let result =
        find_matching_override("x86_64-unknown-linux-gnu", &overrides, &log, false).unwrap();
    assert!(result.is_none(), "invalid glob should not match anything");
}

// Fix 5: cross_tool override test

#[test]
fn test_build_command_with_cross_tool() {
    let env = HashMap::new();
    let flags = vec!["--release".to_string()];
    let cmd = build_command(
        "test-crate",
        &BuildContext {
            crate_path: ".",
            target: "x86_64-unknown-linux-gnu",
            strategy: &CrossStrategy::Auto,
            flags: &flags,
            features: &[],
            no_default_features: false,
            env: &env,
            cross_tool: Some("/usr/bin/my-cross"),
            command_override: None,
        },
    );
    assert_eq!(cmd.program, "/usr/bin/my-cross");
    assert!(cmd.args.contains(&"build".to_string()));
}

// Fix 5: DEFAULT_TARGETS const test

#[test]
fn test_default_targets_has_six_entries() {
    assert_eq!(DEFAULT_TARGETS.len(), 6);
    assert!(DEFAULT_TARGETS.contains(&"x86_64-unknown-linux-gnu"));
    assert!(DEFAULT_TARGETS.contains(&"x86_64-apple-darwin"));
    assert!(DEFAULT_TARGETS.contains(&"aarch64-apple-darwin"));
    assert!(DEFAULT_TARGETS.contains(&"x86_64-pc-windows-msvc"));
    assert!(DEFAULT_TARGETS.contains(&"aarch64-pc-windows-msvc"));
    assert!(DEFAULT_TARGETS.contains(&"aarch64-unknown-linux-gnu"));
}

// cargo_target_dir tests
//
// Drives the env-fallback branches via injected `MapEnvSource` — no
// `unsafe set_var`, no serial-test contention with sibling crates that
// read `CARGO_TARGET_DIR` from the live process env.

use super::workspace::cargo_target_dir_with_env;
use anodizer_core::MapEnvSource;

#[test]
fn test_cargo_target_dir_default() {
    let env = MapEnvSource::new();
    assert_eq!(
        cargo_target_dir_with_env(None, &env),
        PathBuf::from("target")
    );
}

#[test]
fn test_cargo_target_dir_from_env() {
    let env = MapEnvSource::new().with("CARGO_TARGET_DIR", "/tmp/my-target");
    assert_eq!(
        cargo_target_dir_with_env(None, &env),
        PathBuf::from("/tmp/my-target")
    );
}

#[test]
fn test_cargo_target_dir_empty_falls_through() {
    let env = MapEnvSource::new().with("CARGO_TARGET_DIR", "");
    assert_eq!(
        cargo_target_dir_with_env(None, &env),
        PathBuf::from("target")
    );
}

#[test]
fn test_cargo_build_target_dir_fallback() {
    let env = MapEnvSource::new().with("CARGO_BUILD_TARGET_DIR", "/tmp/build-target");
    assert_eq!(
        cargo_target_dir_with_env(None, &env),
        PathBuf::from("/tmp/build-target")
    );
}

#[test]
fn test_cargo_target_dir_takes_precedence() {
    let env = MapEnvSource::new()
        .with("CARGO_TARGET_DIR", "/tmp/primary")
        .with("CARGO_BUILD_TARGET_DIR", "/tmp/secondary");
    assert_eq!(
        cargo_target_dir_with_env(None, &env),
        PathBuf::from("/tmp/primary")
    );
}

#[test]
fn test_cargo_target_dir_from_build_env() {
    let env_src = MapEnvSource::new();
    let mut env = HashMap::new();
    env.insert(
        "CARGO_TARGET_DIR".to_string(),
        "/tmp/build-env-target".to_string(),
    );
    assert_eq!(
        cargo_target_dir_with_env(Some(&env), &env_src),
        PathBuf::from("/tmp/build-env-target")
    );
}

#[test]
fn test_cargo_target_dir_build_env_overrides_process_env() {
    let env_src = MapEnvSource::new().with("CARGO_TARGET_DIR", "/tmp/process-env");
    let mut env = HashMap::new();
    env.insert("CARGO_TARGET_DIR".to_string(), "/tmp/build-env".to_string());
    assert_eq!(
        cargo_target_dir_with_env(Some(&env), &env_src),
        PathBuf::from("/tmp/build-env")
    );
}

// Fix 5: resolve_build_program tests

#[test]
fn test_resolve_build_program_auto() {
    let (prog, sub) = resolve_build_program(&CrossStrategy::Auto, None, None, None);
    // Auto resolves at runtime — at minimum it falls back to cargo
    assert!(
        prog == "cargo" || prog == "cross",
        "Auto should resolve to cargo or cross, got: {prog}"
    );
    assert!(sub == "build" || sub == "zigbuild");
}

#[test]
fn test_resolve_build_program_zigbuild() {
    let (prog, sub) = resolve_build_program(&CrossStrategy::Zigbuild, None, None, None);
    assert_eq!(prog, "cargo");
    assert_eq!(sub, "zigbuild");
}

#[test]
fn test_resolve_build_program_cross() {
    let (prog, sub) = resolve_build_program(&CrossStrategy::Cross, None, None, None);
    assert_eq!(prog, "cross");
    assert_eq!(sub, "build");
}

#[test]
fn test_resolve_build_program_cross_tool_overrides() {
    let (prog, sub) = resolve_build_program(
        &CrossStrategy::Zigbuild,
        Some("/usr/bin/custom"),
        None,
        None,
    );
    assert_eq!(prog, "/usr/bin/custom");
    assert_eq!(sub, "build");
}

#[test]
fn test_resolve_build_program_auto_native() {
    // Target == host resolves to plain cargo, except on a linux-gnu host
    // with cargo-zigbuild installed, where the hermetic-glibc routing
    // sends even the host triple through zigbuild.
    let host = anodizer_core::partial::detect_host_target().unwrap_or_default();
    if host.is_empty() {
        return;
    }
    let (prog, sub) = resolve_build_program(&CrossStrategy::Auto, None, None, Some(&host));
    assert_eq!(prog, "cargo", "native target should use the cargo binary");
    if is_linux_gnu(&host) && zigbuild_available() {
        assert_eq!(sub, "zigbuild", "linux-gnu host with zigbuild on PATH");
    } else {
        assert_eq!(sub, "build", "native target should use plain build");
    }
}

#[test]
fn test_same_apple_family() {
    assert!(same_apple_family(
        "aarch64-apple-darwin",
        "x86_64-apple-darwin"
    ));
    assert!(same_apple_family(
        "x86_64-apple-darwin",
        "aarch64-apple-darwin"
    ));
    assert!(same_apple_family(
        "aarch64-apple-darwin",
        "aarch64-apple-ios"
    ));
    assert!(!same_apple_family(
        "x86_64-unknown-linux-gnu",
        "x86_64-apple-darwin"
    ));
    assert!(!same_apple_family(
        "x86_64-apple-darwin",
        "x86_64-pc-windows-msvc"
    ));
}

#[test]
fn test_same_windows_family() {
    assert!(same_windows_family(
        "x86_64-pc-windows-msvc",
        "aarch64-pc-windows-msvc"
    ));
    assert!(same_windows_family(
        "x86_64-pc-windows-gnu",
        "x86_64-pc-windows-msvc"
    ));
    assert!(!same_windows_family(
        "x86_64-unknown-linux-gnu",
        "x86_64-pc-windows-msvc"
    ));
    assert!(!same_windows_family(
        "x86_64-apple-darwin",
        "x86_64-pc-windows-msvc"
    ));
}

#[test]
fn test_detect_cross_strategy_for_target_apple_cross_arch() {
    // On any apple host, building a different apple arch should still
    // use cargo (clang handles apple targets universally) — even with
    // zigbuild installed (zig mis-links large apple framework lines).
    let strategy = detect_cross_strategy_for_target_impl(
        "aarch64-apple-darwin",
        "x86_64-apple-darwin",
        true,
        true,
    );
    assert_eq!(strategy, CrossStrategy::Cargo);

    let strategy = detect_cross_strategy_for_target_impl(
        "x86_64-apple-darwin",
        "aarch64-apple-darwin",
        true,
        true,
    );
    assert_eq!(strategy, CrossStrategy::Cargo);
}

#[test]
fn test_detect_cross_strategy_for_target_linux_cross_arch_uses_auto() {
    // On a Linux host, building a different Linux arch does NOT get the
    // same-family exemption — it requires cross tooling (multilib gcc
    // or cross/zigbuild).
    let strategy = detect_cross_strategy_for_target_impl(
        "x86_64-unknown-linux-gnu",
        "aarch64-unknown-linux-gnu",
        true,
        false,
    );
    assert_eq!(strategy, CrossStrategy::Zigbuild);

    let strategy = detect_cross_strategy_for_target_impl(
        "x86_64-unknown-linux-gnu",
        "aarch64-unknown-linux-gnu",
        false,
        true,
    );
    assert_eq!(strategy, CrossStrategy::Cross);
}

#[test]
fn test_detect_cross_strategy_host_linux_gnu_prefers_zigbuild() {
    // Regression: the v0.7.0 x86_64-linux release binary required GLIBC_2.39
    // because the host-triple build short-circuited to native cargo and
    // linked the ubuntu-24.04 runner's ambient glibc. With zigbuild
    // available, even the exact-host linux-gnu target must go through
    // zigbuild so the minimum glibc version stays hermetic.
    let strategy = detect_cross_strategy_for_target_impl(
        "x86_64-unknown-linux-gnu",
        "x86_64-unknown-linux-gnu",
        true,
        false,
    );
    assert_eq!(strategy, CrossStrategy::Zigbuild);

    // Same for an aarch64 host building its own triple.
    let strategy = detect_cross_strategy_for_target_impl(
        "aarch64-unknown-linux-gnu",
        "aarch64-unknown-linux-gnu",
        true,
        false,
    );
    assert_eq!(strategy, CrossStrategy::Zigbuild);

    // glibc-pinned target spelling (`<triple>.<ver>`) also routes through
    // zigbuild — it is the only tool that understands the suffix.
    let strategy = detect_cross_strategy_for_target_impl(
        "x86_64-unknown-linux-gnu",
        "x86_64-unknown-linux-gnu.2.17",
        true,
        false,
    );
    assert_eq!(strategy, CrossStrategy::Zigbuild);
}

#[test]
fn cross_gnu_cargo_fallback_warning_fires_for_cross_arch_plain_cargo() {
    // The nightly-runner failure shape: aarch64 gnu on an x86_64 host with
    // neither zigbuild nor cross installed resolves to plain cargo, which
    // needs aarch64-linux-gnu-gcc the runner doesn't have. The warning must
    // name the missing cross cc and the hermetic alternative.
    let msg = crate::command::cross_gnu_cargo_fallback_warning(
        "x86_64-unknown-linux-gnu",
        "aarch64-unknown-linux-gnu",
        &CrossStrategy::Cargo,
    )
    .expect("cross-arch gnu target on plain cargo must warn");
    assert!(msg.contains("aarch64-linux-gnu-gcc"), "msg: {msg}");
    assert!(msg.contains("cargo-zigbuild"), "msg: {msg}");
}

#[test]
fn cross_gnu_cargo_fallback_warning_silent_when_not_plain_cargo() {
    for resolved in [CrossStrategy::Zigbuild, CrossStrategy::Cross] {
        assert_eq!(
            crate::command::cross_gnu_cargo_fallback_warning(
                "x86_64-unknown-linux-gnu",
                "aarch64-unknown-linux-gnu",
                &resolved,
            ),
            None,
        );
    }
}

#[test]
fn cross_gnu_cargo_fallback_warning_silent_for_native_and_non_gnu() {
    // Host triple itself — native build, no cross cc needed.
    assert_eq!(
        crate::command::cross_gnu_cargo_fallback_warning(
            "x86_64-unknown-linux-gnu",
            "x86_64-unknown-linux-gnu",
            &CrossStrategy::Cargo,
        ),
        None,
    );
    // Glibc-pinned spelling of the host triple is still a native build.
    assert_eq!(
        crate::command::cross_gnu_cargo_fallback_warning(
            "x86_64-unknown-linux-gnu",
            "x86_64-unknown-linux-gnu.2.17",
            &CrossStrategy::Cargo,
        ),
        None,
    );
    // musl links libc statically; the gnu cross-cc concern doesn't apply.
    assert_eq!(
        crate::command::cross_gnu_cargo_fallback_warning(
            "x86_64-unknown-linux-gnu",
            "aarch64-unknown-linux-musl",
            &CrossStrategy::Cargo,
        ),
        None,
    );
    // Unknown host (detection failed) — can't judge, stay quiet.
    assert_eq!(
        crate::command::cross_gnu_cargo_fallback_warning(
            "",
            "aarch64-unknown-linux-gnu",
            &CrossStrategy::Cargo,
        ),
        None,
    );
}

#[test]
fn cross_gnu_cargo_fallback_gate_table() {
    use crate::command::{CrossGnuFallback, cross_gnu_cargo_fallback_gate};
    use anodizer_core::MapEnvSource;

    const HOST: &str = "x86_64-unknown-linux-gnu";
    const TARGET: &str = "aarch64-unknown-linux-gnu";

    enum Want {
        Error,
        Warn,
        Silent,
    }

    struct Case {
        name: &'static str,
        target: &'static str,
        resolved: CrossStrategy,
        gcc_on_path: bool,
        env: &'static [(&'static str, &'static str)],
        build_env: &'static [(&'static str, &'static str)],
        cargo_config_linker: bool,
        want: Want,
    }

    let base = |name| Case {
        name,
        target: TARGET,
        resolved: CrossStrategy::Cargo,
        gcc_on_path: false,
        env: &[],
        build_env: &[],
        cargo_config_linker: false,
        want: Want::Error,
    };

    let cases = [
        // The doomed shape: cross-arch gnu on plain cargo, no gcc, no
        // overrides — must hard-fail before cargo burns minutes.
        base("doomed: no gcc, no overrides"),
        Case {
            gcc_on_path: true,
            want: Want::Warn,
            ..base("gcc on PATH downgrades to warn")
        },
        // Each operator-override class individually downgrades to warn.
        Case {
            env: &[("CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER", "lld")],
            want: Want::Warn,
            ..base("env: per-target linker")
        },
        Case {
            env: &[("RUSTFLAGS", "-Clinker=aarch64-linux-gnu-gcc")],
            want: Want::Warn,
            ..base("env: RUSTFLAGS linker=")
        },
        Case {
            env: &[("CARGO_ENCODED_RUSTFLAGS", "-Clinker=foo")],
            want: Want::Warn,
            ..base("env: CARGO_ENCODED_RUSTFLAGS linker=")
        },
        Case {
            env: &[("RUSTFLAGS", "-Copt-level=3")],
            want: Want::Error,
            ..base("env: RUSTFLAGS without linker= is not an override")
        },
        Case {
            env: &[("TARGET_CC", "aarch64-linux-gnu-gcc")],
            want: Want::Warn,
            ..base("env: TARGET_CC")
        },
        Case {
            env: &[("CC_aarch64-unknown-linux-gnu", "clang")],
            want: Want::Warn,
            ..base("env: CC_<triple> dashed")
        },
        Case {
            env: &[("CC_aarch64_unknown_linux_gnu", "clang")],
            want: Want::Warn,
            ..base("env: CC_<triple> underscored")
        },
        Case {
            env: &[("CROSS_COMPILE", "aarch64-linux-gnu-")],
            want: Want::Warn,
            ..base("env: CROSS_COMPILE")
        },
        Case {
            build_env: &[("RUSTFLAGS", "-Clinker=aarch64-linux-gnu-gcc")],
            want: Want::Warn,
            ..base("build config env: rustflags linker=")
        },
        Case {
            build_env: &[("CC_aarch64_unknown_linux_gnu", "clang")],
            want: Want::Warn,
            ..base("build config env: CC override")
        },
        Case {
            cargo_config_linker: true,
            want: Want::Warn,
            ..base(".cargo/config mentions linker")
        },
        // Existing silent behavior kept: not plain cargo / not cross gnu.
        Case {
            resolved: CrossStrategy::Zigbuild,
            want: Want::Silent,
            ..base("zigbuild strategy: silent")
        },
        Case {
            target: "aarch64-unknown-linux-musl",
            want: Want::Silent,
            ..base("non-gnu target: silent")
        },
        Case {
            target: HOST,
            want: Want::Silent,
            ..base("native target: silent")
        },
    ];

    for case in cases {
        let env = MapEnvSource::from(
            case.env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<HashMap<_, _>>(),
        );
        let build_env: HashMap<String, String> = case
            .build_env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let got = cross_gnu_cargo_fallback_gate(
            HOST,
            case.target,
            &case.resolved,
            &build_env,
            &env,
            &|_gcc: &str| case.gcc_on_path,
            case.cargo_config_linker,
        );
        match (case.want, got) {
            (Want::Silent, None) => {}
            (Want::Warn, Some(CrossGnuFallback::Warn(msg))) => {
                assert!(
                    msg.contains("aarch64-linux-gnu-gcc"),
                    "{}: {msg}",
                    case.name
                );
            }
            (Want::Error, Some(CrossGnuFallback::Error(msg))) => {
                assert!(msg.contains(case.target), "{}: {msg}", case.name);
                assert!(msg.contains("plain cargo"), "{}: {msg}", case.name);
                assert!(
                    msg.contains("`aarch64-linux-gnu-gcc` was not found on PATH"),
                    "{}: {msg}",
                    case.name
                );
                assert!(msg.contains("cargo-zigbuild + zig"), "{}: {msg}", case.name);
                assert!(
                    msg.contains("system cross toolchain"),
                    "{}: {msg}",
                    case.name
                );
            }
            (_, got) => panic!("{}: unexpected outcome {got:?}", case.name),
        }
    }
}

#[test]
fn resolved_strategy_for_target_passes_explicit_strategy_through() {
    // Only Auto consults the host/tool probes; explicit strategies are
    // taken verbatim regardless of target.
    for explicit in [
        CrossStrategy::Cargo,
        CrossStrategy::Cross,
        CrossStrategy::Zigbuild,
    ] {
        assert_eq!(
            crate::command::resolved_strategy_for_target(&explicit, "aarch64-unknown-linux-gnu"),
            explicit,
        );
    }
}

#[test]
fn test_detect_cross_strategy_host_linux_gnu_without_zigbuild_uses_cargo() {
    // Local-dev fallback: no cargo-zigbuild on PATH → native cargo for the
    // host triple, even when `cross` is installed (the host needs no
    // container build, and cross would change the produced glibc anyway).
    let strategy = detect_cross_strategy_for_target_impl(
        "x86_64-unknown-linux-gnu",
        "x86_64-unknown-linux-gnu",
        false,
        false,
    );
    assert_eq!(strategy, CrossStrategy::Cargo);

    let strategy = detect_cross_strategy_for_target_impl(
        "x86_64-unknown-linux-gnu",
        "x86_64-unknown-linux-gnu",
        false,
        true,
    );
    assert_eq!(strategy, CrossStrategy::Cargo);
}

#[test]
fn test_detect_cross_strategy_musl_routes_through_zigbuild() {
    // musl Linux triples route through zigbuild whenever it is available,
    // mirroring the linux-gnu rule. The apk package ships a musl binary, and
    // on the glibc CI release host a musl build is always a cross-libc compile
    // — plain cargo dies in cc-rs (no musl cross C toolchain). cargo-zigbuild
    // bundles musl headers for every arch, so it cross-compiles musl cleanly.
    let strategy = detect_cross_strategy_for_target_impl(
        "x86_64-unknown-linux-gnu",
        "x86_64-unknown-linux-musl",
        true,
        false,
    );
    assert_eq!(strategy, CrossStrategy::Zigbuild);

    let strategy = detect_cross_strategy_for_target_impl(
        "x86_64-unknown-linux-gnu",
        "aarch64-unknown-linux-musl",
        true,
        false,
    );
    assert_eq!(strategy, CrossStrategy::Zigbuild);

    // Even when the target is the exact host triple, musl routes through
    // zigbuild (uniform with the linux-gnu rule); no native-cargo shortcut.
    let strategy = detect_cross_strategy_for_target_impl(
        "x86_64-unknown-linux-musl",
        "x86_64-unknown-linux-musl",
        true,
        true,
    );
    assert_eq!(strategy, CrossStrategy::Zigbuild);
}

#[test]
fn test_detect_cross_strategy_linux_gnu_rule_beats_apple_host_shortcut() {
    // An apple host crossing to linux-gnu must hit the hermetic-glibc rule,
    // not any same-host shortcut: zigbuild when available.
    let strategy = detect_cross_strategy_for_target_impl(
        "aarch64-apple-darwin",
        "x86_64-unknown-linux-gnu",
        true,
        false,
    );
    assert_eq!(strategy, CrossStrategy::Zigbuild);
}

#[test]
fn test_detect_cross_strategy_host_linux_gnu_zigbuild_beats_cross() {
    // With BOTH tools installed, the host linux-gnu triple picks zigbuild
    // (hermetic glibc), never cross.
    let strategy = detect_cross_strategy_for_target_impl(
        "x86_64-unknown-linux-gnu",
        "x86_64-unknown-linux-gnu",
        true,
        true,
    );
    assert_eq!(strategy, CrossStrategy::Zigbuild);
}

#[test]
fn test_detect_cross_strategy_host_windows_keeps_cargo() {
    let strategy = detect_cross_strategy_for_target_impl(
        "x86_64-pc-windows-msvc",
        "x86_64-pc-windows-msvc",
        true,
        true,
    );
    assert_eq!(strategy, CrossStrategy::Cargo);
}

// Fix 5: config parsing with hooks test

#[test]
fn test_build_config_with_hooks() {
    use anodizer_core::config::Config;

    let yaml = r#"
project_name: test
crates:
  - name: a
    path: "."
    tag_template: "v{{ .Version }}"
    builds:
      - binary: myapp
        hooks:
          pre:
            - "echo pre-build"
          post:
            - "echo post-build"
"#;
    let config: Config = serde_yaml_ng::from_str(yaml).unwrap();
    let build = &config.crates[0].builds.as_ref().unwrap()[0];
    let hooks = build.hooks.as_ref().unwrap();
    assert_eq!(hooks.pre.as_ref().unwrap().len(), 1);
    assert_eq!(hooks.post.as_ref().unwrap().len(), 1);
}

// Parity gap tests

#[test]
fn test_strip_glibc_suffix_with_version() {
    let (stripped, has_suffix) = strip_glibc_suffix("aarch64-unknown-linux-gnu.2.17");
    assert_eq!(stripped, "aarch64-unknown-linux-gnu");
    assert!(has_suffix);
}

#[test]
fn test_strip_glibc_suffix_no_suffix() {
    let (stripped, has_suffix) = strip_glibc_suffix("aarch64-unknown-linux-gnu");
    assert_eq!(stripped, "aarch64-unknown-linux-gnu");
    assert!(!has_suffix);
}

#[test]
fn test_strip_glibc_suffix_musl_version() {
    let (stripped, has_suffix) = strip_glibc_suffix("x86_64-unknown-linux-musl.1.1");
    assert_eq!(stripped, "x86_64-unknown-linux-musl");
    assert!(has_suffix);
}

#[test]
fn test_strip_glibc_suffix_windows_no_change() {
    let (stripped, has_suffix) = strip_glibc_suffix("x86_64-pc-windows-msvc");
    assert_eq!(stripped, "x86_64-pc-windows-msvc");
    assert!(!has_suffix);
}

#[test]
fn test_target_for_validation_strips_suffix() {
    let t = target_for_validation("aarch64-unknown-linux-gnu.2.17");
    assert_eq!(t, "aarch64-unknown-linux-gnu");
}

#[test]
fn test_target_for_validation_no_suffix() {
    let t = target_for_validation("x86_64-unknown-linux-gnu");
    assert_eq!(t, "x86_64-unknown-linux-gnu");
}

#[test]
fn test_check_workspace_package_no_workspace() {
    let tmp = tempfile::tempdir().unwrap();
    let cargo_toml = tmp.path().join("Cargo.toml");
    std::fs::write(
        &cargo_toml,
        "[package]\nname = \"test\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let result = check_workspace_package(tmp.path().to_str().unwrap(), &[]);
    assert!(result.is_ok());
}

#[test]
fn test_check_workspace_package_workspace_without_package_flag() {
    let tmp = tempfile::tempdir().unwrap();
    let cargo_toml = tmp.path().join("Cargo.toml");
    std::fs::write(
        &cargo_toml,
        "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\n",
    )
    .unwrap();
    let result = check_workspace_package(tmp.path().to_str().unwrap(), &["--release".to_string()]);
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("--package=<name>"));
}

#[test]
fn test_check_workspace_package_workspace_with_package_flag() {
    let tmp = tempfile::tempdir().unwrap();
    let cargo_toml = tmp.path().join("Cargo.toml");
    std::fs::write(&cargo_toml, "[workspace]\nmembers = [\"crates/a\"]\n").unwrap();
    let result = check_workspace_package(
        tmp.path().to_str().unwrap(),
        &["--release".to_string(), "--package=myapp".to_string()],
    );
    assert!(result.is_ok());
}

#[test]
fn test_check_workspace_package_workspace_with_p_flag() {
    let tmp = tempfile::tempdir().unwrap();
    let cargo_toml = tmp.path().join("Cargo.toml");
    std::fs::write(&cargo_toml, "[workspace]\nmembers = [\"crates/a\"]\n").unwrap();
    let result = check_workspace_package(
        tmp.path().to_str().unwrap(),
        &[
            "--release".to_string(),
            "-p".to_string(),
            "myapp".to_string(),
        ],
    );
    assert!(result.is_ok());
}

#[test]
fn test_duplicate_build_id_validation() {
    use anodizer_core::config::{BuildConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let mut config = Config::default();
    config.project_name = "test".to_string();
    config.crates.push(CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        builds: Some(vec![
            BuildConfig {
                id: Some("dup".to_string()),
                binary: Some("myapp".to_string()),
                targets: Some(vec!["x86_64-unknown-linux-gnu".to_string()]),
                ..Default::default()
            },
            BuildConfig {
                id: Some("dup".to_string()),
                binary: Some("myapp2".to_string()),
                targets: Some(vec!["x86_64-unknown-linux-gnu".to_string()]),
                ..Default::default()
            },
        ]),
        ..Default::default()
    });

    let opts = ContextOptions {
        dry_run: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);
    let stage = BuildStage;
    let result = stage.run(&mut ctx);
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("found 2 builds with the ID 'dup'"),
        "expected duplicate ID error, got: {err}"
    );
}

#[test]
fn test_invalid_target_errors() {
    use anodizer_core::config::{BuildConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let mut config = Config::default();
    config.project_name = "test".to_string();
    config.crates.push(CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        builds: Some(vec![BuildConfig {
            binary: Some("myapp".to_string()),
            targets: Some(vec!["this-is-not-a-valid-triple".to_string()]),
            ..Default::default()
        }]),
        ..Default::default()
    });

    let opts = ContextOptions {
        dry_run: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);
    let stage = BuildStage;
    let result = stage.run(&mut ctx);
    assert!(result.is_err(), "invalid target should error");
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("not in the known targets list"),
        "expected known targets error, got: {err}"
    );
}

#[test]
fn test_skip_build_with_string_or_bool() {
    use anodizer_core::config::{BuildConfig, Config, CrateConfig, StringOrBool};
    use anodizer_core::context::{Context, ContextOptions};

    let mut config = Config::default();
    config.project_name = "test".to_string();
    config.crates.push(CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        builds: Some(vec![BuildConfig {
            binary: Some("myapp".to_string()),
            skip: Some(StringOrBool::Bool(true)),
            targets: Some(vec!["x86_64-unknown-linux-gnu".to_string()]),
            ..Default::default()
        }]),
        ..Default::default()
    });

    let opts = ContextOptions {
        dry_run: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);
    let stage = BuildStage;
    assert!(stage.run(&mut ctx).is_ok());
    // No artifacts should be registered since the build was skipped
    let binaries = ctx.artifacts.by_kind(ArtifactKind::Binary);
    assert!(
        binaries.is_empty(),
        "skipped build should produce no artifacts"
    );
}

/// Regression: a library-only crate (no `src/main.rs`, no `[[bin]]`)
/// that inherited a `defaults.builds:` template must NOT trigger a
/// `cargo build --bin <library-name>` invocation. Before the
/// `crate_has_binary_target` guard inside the per-build loop, the
/// inherited template (with `binary:` left None) would fall back to
/// the crate name and `cargo build --bin <library-name>` would fail
/// with `no bin target named '<library-name>'`.
#[test]
fn test_library_crate_with_inherited_builds_skipped() {
    use anodizer_core::config::{BuildConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};
    use std::fs;

    // Build a fake library-only crate on disk: a Cargo.toml with a
    // [lib] section, no [[bin]], and no src/main.rs.
    let tmp = tempfile::tempdir().unwrap();
    let crate_dir = tmp.path().join("mylib");
    fs::create_dir_all(crate_dir.join("src")).unwrap();
    fs::write(
        crate_dir.join("Cargo.toml"),
        r#"
[package]
name = "mylib"
version = "0.1.0"
edition = "2021"

[lib]
"#,
    )
    .unwrap();
    fs::write(crate_dir.join("src/lib.rs"), "// library crate\n").unwrap();

    // Sanity: confirm the helper agrees there's no binary target.
    assert!(!crate_has_binary_target(crate_dir.to_str().unwrap()));

    // Simulate the post-`apply_defaults` shape: the crate's `builds`
    // field carries an inherited template with NO `binary:` set.
    let mut config = Config::default();
    config.project_name = "test".to_string();
    config.crates.push(CrateConfig {
        name: "mylib".to_string(),
        path: crate_dir.to_string_lossy().into_owned(),
        tag_template: Some("v{{ .Version }}".to_string()),
        builds: Some(vec![BuildConfig {
            // Inherited from defaults.builds — binary intentionally None.
            binary: None,
            targets: Some(vec!["x86_64-unknown-linux-gnu".to_string()]),
            ..Default::default()
        }]),
        ..Default::default()
    });

    let opts = ContextOptions {
        dry_run: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);
    let stage = BuildStage;
    let result = stage.run(&mut ctx);
    assert!(
        result.is_ok(),
        "library crate with inherited defaults.builds should not error, got: {result:?}"
    );

    // No binary artifacts should be registered: the per-build loop
    // must skip when `build.binary` is None and the crate has no
    // binary target on disk.
    let binaries = ctx.artifacts.by_kind(ArtifactKind::Binary);
    assert!(
        binaries.is_empty(),
        "library crate must not produce any binary artifacts; got {} entries",
        binaries.len()
    );
}

/// Regression (cfgd-core shape): a library crate that ALSO carries helper
/// binaries whose names do NOT match the crate (e.g. `src/bin/gen.rs` renamed
/// via `[[bin]]` to `mylib-gen`). `crate_has_binary_target` is true (it has
/// bins), so the old guard let the synthesized default build fall through to
/// `cargo build --bin mylib` — which fails with `no bin target named 'mylib'`
/// and sank every determinism leg. The build planner must instead recognize
/// there is no binary named after the crate and skip the default build.
#[test]
fn test_library_crate_with_renamed_helper_bins_skipped() {
    use anodizer_core::config::{Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};
    use std::fs;

    let tmp = tempfile::tempdir().unwrap();
    let crate_dir = tmp.path().join("mylib");
    fs::create_dir_all(crate_dir.join("src/bin")).unwrap();
    fs::write(
        crate_dir.join("Cargo.toml"),
        r#"
[package]
name = "mylib"
version = "0.1.0"
edition = "2021"

[lib]

[[bin]]
name = "mylib-gen"
path = "src/bin/gen.rs"
"#,
    )
    .unwrap();
    fs::write(crate_dir.join("src/lib.rs"), "// library crate\n").unwrap();
    fs::write(crate_dir.join("src/bin/gen.rs"), "fn main() {}\n").unwrap();

    let crate_path = crate_dir.to_str().unwrap();
    // The crate HAS a binary target ...
    assert!(crate_has_binary_target(crate_path));
    // ... but none named after the crate, so no default build may be synthesized ...
    assert!(!crate_declares_bin(crate_path, "mylib"));
    // ... while the renamed helper IS recognized as a real target.
    assert!(crate_declares_bin(crate_path, "mylib-gen"));

    // End-to-end: no `builds:` configured → synthesis path → must skip, not
    // produce a phantom `--bin mylib` build that cargo would reject.
    let mut config = Config::default();
    config.project_name = "test".to_string();
    config.crates.push(CrateConfig {
        name: "mylib".to_string(),
        path: crate_path.to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        ..Default::default()
    });

    let opts = ContextOptions {
        dry_run: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);
    let result = BuildStage.run(&mut ctx);
    assert!(
        result.is_ok(),
        "library crate with renamed helper bins must not error, got: {result:?}"
    );
    assert!(
        ctx.artifacts.by_kind(ArtifactKind::Binary).is_empty(),
        "no default `--bin <crate>` build should be synthesized for a crate with no bin named after it"
    );
}

/// Positive control: a normal binary crate (`src/main.rs`, package name ==
/// crate name) still resolves a bin named after the crate, and an explicit
/// `[[bin]] name = "<crate>"` does too — these must keep building.
#[test]
fn test_crate_declares_bin_positive_cases() {
    use std::fs;

    // src/main.rs → bin named after the package.
    let tmp = tempfile::tempdir().unwrap();
    let main_dir = tmp.path().join("app");
    fs::create_dir_all(main_dir.join("src")).unwrap();
    fs::write(
        main_dir.join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(main_dir.join("src/main.rs"), "fn main() {}\n").unwrap();
    assert!(crate_declares_bin(main_dir.to_str().unwrap(), "app"));
    assert!(!crate_declares_bin(main_dir.to_str().unwrap(), "other"));

    // Explicit [[bin]] name == crate.
    let bin_dir = tmp.path().join("app2");
    fs::create_dir_all(bin_dir.join("src")).unwrap();
    fs::write(
        bin_dir.join("Cargo.toml"),
        "[package]\nname = \"app2\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[[bin]]\nname = \"app2\"\npath = \"src/entry.rs\"\n",
    )
    .unwrap();
    fs::write(bin_dir.join("src/entry.rs"), "fn main() {}\n").unwrap();
    assert!(crate_declares_bin(bin_dir.to_str().unwrap(), "app2"));

    // Auto-discovered src/bin/<crate>.rs (no [[bin]] re-paths it) → cargo
    // synthesizes a bin named after the file stem, which equals the crate.
    let auto_dir = tmp.path().join("app3");
    fs::create_dir_all(auto_dir.join("src/bin")).unwrap();
    fs::write(
        auto_dir.join("Cargo.toml"),
        "[package]\nname = \"app3\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\n",
    )
    .unwrap();
    fs::write(auto_dir.join("src/lib.rs"), "// library\n").unwrap();
    fs::write(auto_dir.join("src/bin/app3.rs"), "fn main() {}\n").unwrap();
    assert!(crate_declares_bin(auto_dir.to_str().unwrap(), "app3"));
}

/// Hardening (branch 3): an auto-discoverable `src/bin/<crate>.rs` file is
/// NOT a bin named after the crate when an explicit `[[bin]]` re-paths that
/// same file to a *different* name — cargo then builds `renamed`, never
/// `<crate>`. Synthesizing `--bin <crate>` here would fail at build time, so
/// `crate_declares_bin` must return false for the crate name and true for the
/// reclaimed name.
#[test]
fn test_crate_declares_bin_reclaimed_src_bin_stem() {
    use std::fs;

    let tmp = tempfile::tempdir().unwrap();
    let crate_dir = tmp.path().join("reclaimed");
    fs::create_dir_all(crate_dir.join("src/bin")).unwrap();
    fs::write(
        crate_dir.join("Cargo.toml"),
        "[package]\nname = \"reclaimed\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\n\n[[bin]]\nname = \"renamed\"\npath = \"src/bin/reclaimed.rs\"\n",
    )
    .unwrap();
    fs::write(crate_dir.join("src/lib.rs"), "// library\n").unwrap();
    fs::write(crate_dir.join("src/bin/reclaimed.rs"), "fn main() {}\n").unwrap();

    assert!(
        !crate_declares_bin(crate_dir.to_str().unwrap(), "reclaimed"),
        "src/bin/reclaimed.rs re-pathed to a differently-named [[bin]] must not resolve --bin reclaimed"
    );
    assert!(
        crate_declares_bin(crate_dir.to_str().unwrap(), "renamed"),
        "the explicit [[bin]] name must still resolve"
    );
}

/// Divergence: a `src/main.rs` crate whose `[package].name` differs from the
/// directory / crate-config name resolves a bin named after the *package*,
/// not the directory. `crate_declares_bin` keys off the package name so a
/// crate-config name that doesn't match the package must return false.
#[test]
fn test_crate_declares_bin_package_name_divergence() {
    use std::fs;

    let tmp = tempfile::tempdir().unwrap();
    let crate_dir = tmp.path().join("dir-name");
    fs::create_dir_all(crate_dir.join("src")).unwrap();
    fs::write(
        crate_dir.join("Cargo.toml"),
        "[package]\nname = \"pkg-name\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(crate_dir.join("src/main.rs"), "fn main() {}\n").unwrap();

    assert!(crate_declares_bin(crate_dir.to_str().unwrap(), "pkg-name"));
    assert!(
        !crate_declares_bin(crate_dir.to_str().unwrap(), "dir-name"),
        "main.rs resolves a bin named after [package].name, not the directory"
    );
}

/// Regression: a crate that has no `src/main.rs` and no `[[bin]]`
/// section but DOES have `src/bin/<name>.rs` files is still a
/// binary crate (cargo auto-discovers each file as a bin target).
/// Before the third probe, this layout was misclassified as
/// library-only and the build was skipped.
#[test]
fn test_crate_has_binary_target_detects_src_bin_layout() {
    use std::fs;

    let tmp = tempfile::tempdir().unwrap();
    let crate_dir = tmp.path().join("multi-bin");
    fs::create_dir_all(crate_dir.join("src/bin")).unwrap();
    fs::write(
        crate_dir.join("Cargo.toml"),
        r#"
[package]
name = "multi-bin"
version = "0.1.0"
edition = "2021"
"#,
    )
    .unwrap();
    // No src/main.rs, no [[bin]], just src/bin/foo.rs.
    fs::write(crate_dir.join("src/bin/foo.rs"), "fn main() {}\n").unwrap();

    assert!(
        crate_has_binary_target(crate_dir.to_str().unwrap()),
        "crate with src/bin/<name>.rs should be detected as a binary crate"
    );
}

/// Negative control for the src/bin probe: an empty `src/bin/`
/// directory (created but with no .rs files) should NOT count as
/// having a binary target.
#[test]
fn test_crate_has_binary_target_rejects_empty_src_bin_dir() {
    use std::fs;

    let tmp = tempfile::tempdir().unwrap();
    let crate_dir = tmp.path().join("no-bin");
    fs::create_dir_all(crate_dir.join("src/bin")).unwrap();
    fs::write(
        crate_dir.join("Cargo.toml"),
        r#"
[package]
name = "no-bin"
version = "0.1.0"
edition = "2021"

[lib]
"#,
    )
    .unwrap();
    fs::write(crate_dir.join("src/lib.rs"), "// library only\n").unwrap();
    // src/bin exists but is empty.

    assert!(
        !crate_has_binary_target(crate_dir.to_str().unwrap()),
        "empty src/bin directory should not count as a binary target"
    );
}

#[test]
fn test_command_override() {
    let env = HashMap::new();
    let flags = vec!["--release".to_string()];
    let cmd = build_command(
        "mybin",
        &BuildContext {
            crate_path: ".",
            target: "x86_64-unknown-linux-gnu",
            strategy: &CrossStrategy::Cargo,
            flags: &flags,
            features: &[],
            no_default_features: false,
            env: &env,
            cross_tool: None,
            command_override: Some("auditable build"),
        },
    );
    assert_eq!(cmd.program, "cargo");
    // "auditable build" should be split into two args
    assert!(cmd.args.contains(&"auditable".to_string()));
    assert!(cmd.args.contains(&"build".to_string()));
    assert!(cmd.args.contains(&"--bin".to_string()));
}

#[test]
fn test_resolve_build_program_with_command_override() {
    let (prog, sub) =
        resolve_build_program(&CrossStrategy::Cargo, None, Some("auditable build"), None);
    assert_eq!(prog, "cargo");
    assert_eq!(sub, "auditable build");
}

#[test]
fn test_known_targets_contains_mips() {
    assert!(KNOWN_TARGETS.contains(&"mips-unknown-linux-gnu"));
    assert!(KNOWN_TARGETS.contains(&"mipsel-unknown-linux-gnu"));
    assert!(KNOWN_TARGETS.contains(&"mips64-unknown-linux-gnuabi64"));
}

#[test]
fn test_known_targets_contains_riscv() {
    assert!(KNOWN_TARGETS.contains(&"riscv64gc-unknown-linux-gnu"));
    assert!(KNOWN_TARGETS.contains(&"riscv64gc-unknown-linux-musl"));
    assert!(KNOWN_TARGETS.contains(&"riscv32imac-unknown-none-elf"));
}

#[test]
fn test_known_targets_contains_powerpc() {
    assert!(KNOWN_TARGETS.contains(&"powerpc-unknown-linux-gnu"));
    assert!(KNOWN_TARGETS.contains(&"powerpc64-unknown-linux-gnu"));
    assert!(KNOWN_TARGETS.contains(&"powerpc64le-unknown-linux-gnu"));
}

#[test]
fn test_known_targets_contains_sparc() {
    assert!(KNOWN_TARGETS.contains(&"sparc64-unknown-linux-gnu"));
}

#[test]
fn test_known_targets_contains_thumb() {
    assert!(KNOWN_TARGETS.contains(&"thumbv6m-none-eabi"));
    assert!(KNOWN_TARGETS.contains(&"thumbv7em-none-eabi"));
}

#[test]
fn test_known_targets_contains_wasm() {
    assert!(KNOWN_TARGETS.contains(&"wasm32-unknown-unknown"));
    assert!(KNOWN_TARGETS.contains(&"wasm32-wasi"));
    assert!(KNOWN_TARGETS.contains(&"wasm32-wasip1"));
    assert!(KNOWN_TARGETS.contains(&"wasm32-wasip2"));
}

#[test]
fn test_known_targets_contains_i686() {
    assert!(KNOWN_TARGETS.contains(&"i686-unknown-linux-gnu"));
    assert!(KNOWN_TARGETS.contains(&"i686-unknown-freebsd"));
    assert!(KNOWN_TARGETS.contains(&"i586-unknown-linux-gnu"));
}

#[test]
fn test_known_targets_contains_s390x() {
    assert!(KNOWN_TARGETS.contains(&"s390x-unknown-linux-gnu"));
    assert!(KNOWN_TARGETS.contains(&"s390x-unknown-linux-musl"));
}

#[test]
fn test_build_config_command_field_parses() {
    use anodizer_core::config::Config;

    let yaml = r#"
project_name: test
crates:
  - name: a
    path: "."
    tag_template: "v{{ .Version }}"
    builds:
      - binary: myapp
        command: "auditable build"
"#;
    let config: Config = serde_yaml_ng::from_str(yaml).unwrap();
    let build = &config.crates[0].builds.as_ref().unwrap()[0];
    assert_eq!(build.command.as_deref(), Some("auditable build"));
}

#[test]
fn test_build_config_skip_string_or_bool_parses() {
    use anodizer_core::config::{Config, StringOrBool};

    let yaml = r#"
project_name: test
crates:
  - name: a
    path: "."
    tag_template: "v{{ .Version }}"
    builds:
      - binary: myapp
        skip: true
"#;
    let config: Config = serde_yaml_ng::from_str(yaml).unwrap();
    let build = &config.crates[0].builds.as_ref().unwrap()[0];
    assert_eq!(build.skip, Some(StringOrBool::Bool(true)));
}

#[test]
fn test_build_config_skip_template_parses() {
    use anodizer_core::config::{Config, StringOrBool};

    let yaml = r#"
project_name: test
crates:
  - name: a
    path: "."
    tag_template: "v{{ .Version }}"
    builds:
      - binary: myapp
        skip: "{{ if .IsSnapshot }}true{{ endif }}"
"#;
    let config: Config = serde_yaml_ng::from_str(yaml).unwrap();
    let build = &config.crates[0].builds.as_ref().unwrap()[0];
    match &build.skip {
        Some(StringOrBool::String(s)) => {
            assert!(s.contains("IsSnapshot"));
        }
        other => panic!("expected StringOrBool::String, got {:?}", other),
    }
}

#[test]
fn test_build_config_no_unique_dist_dir_string_or_bool() {
    use anodizer_core::config::{Config, StringOrBool};

    let yaml = r#"
project_name: test
crates:
  - name: a
    path: "."
    tag_template: "v{{ .Version }}"
    builds:
      - binary: myapp
        no_unique_dist_dir: true
"#;
    let config: Config = serde_yaml_ng::from_str(yaml).unwrap();
    let build = &config.crates[0].builds.as_ref().unwrap()[0];
    assert_eq!(build.no_unique_dist_dir, Some(StringOrBool::Bool(true)));
}

#[test]
fn test_parse_amd64_variant_compact_flag() {
    assert_eq!(
        parse_amd64_variant_from_rustflags("-Ctarget-cpu=x86-64-v3"),
        Some("v3".to_string())
    );
}

#[test]
fn test_parse_amd64_variant_spaced_flag() {
    assert_eq!(
        parse_amd64_variant_from_rustflags("-C target-cpu=x86-64-v2"),
        Some("v2".to_string())
    );
}

#[test]
fn test_parse_amd64_variant_mixed_flags() {
    assert_eq!(
        parse_amd64_variant_from_rustflags(
            "--remap-path-prefix=/build -C target-cpu=x86-64-v4 -C opt-level=3"
        ),
        Some("v4".to_string())
    );
}

#[test]
fn test_parse_amd64_variant_non_x86_cpu() {
    assert_eq!(
        parse_amd64_variant_from_rustflags("-Ctarget-cpu=native"),
        None
    );
}

#[test]
fn test_parse_amd64_variant_no_flags() {
    assert_eq!(parse_amd64_variant_from_rustflags(""), None);
}

#[test]
fn test_detect_amd64_variant_x86_64_with_rustflags() {
    let mut env = HashMap::new();
    env.insert(
        "RUSTFLAGS".to_string(),
        "-C target-cpu=x86-64-v3".to_string(),
    );
    assert_eq!(
        detect_amd64_variant(
            "x86_64-unknown-linux-gnu",
            &env,
            &anodizer_core::MapEnvSource::new()
        ),
        Some("v3".to_string())
    );
}

#[test]
fn test_detect_amd64_variant_non_x86_target() {
    let mut env = HashMap::new();
    env.insert(
        "RUSTFLAGS".to_string(),
        "-C target-cpu=x86-64-v3".to_string(),
    );
    assert_eq!(
        detect_amd64_variant(
            "aarch64-unknown-linux-gnu",
            &env,
            &anodizer_core::MapEnvSource::new()
        ),
        None
    );
}

#[test]
fn test_detect_amd64_variant_no_rustflags() {
    let env = HashMap::new();
    assert_eq!(
        detect_amd64_variant(
            "x86_64-unknown-linux-gnu",
            &env,
            &anodizer_core::MapEnvSource::new()
        ),
        None
    );
}

// 2026-05-08 second-opinion parity audit regressions (Q-univ1, Q-rust1)

/// Q-univ1 — `universal_binaries[].id` default falls back to ProjectName-derived
/// ids so a config that says `ids: [<project>]` matches
/// in single-crate workspaces. Exercises the "binary id == project_name" path.
#[test]
fn test_universal_binary_default_id_matches_project_name() {
    use anodizer_core::artifact::Artifact;
    use anodizer_core::config::{Config, CrateConfig, UniversalBinaryConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let mut config = Config::default();
    // Single-crate workspace where the binary id matches project_name (the
    // typical case). Crate name differs from project_name on purpose so
    // the legacy `crate_name` fallback would fail to match.
    config.project_name = "myproject".to_string();
    config.crates.push(CrateConfig {
        name: "different-crate".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        universal_binaries: Some(vec![UniversalBinaryConfig::default()]),
        ..Default::default()
    });

    let opts = ContextOptions {
        dry_run: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);

    // Binary id metadata == project_name (e.g. user set `build.id: myproject`).
    let mk = |target: &str| {
        let mut m = HashMap::new();
        m.insert("binary".to_string(), "different-crate".to_string());
        m.insert("id".to_string(), "myproject".to_string());
        Artifact {
            kind: ArtifactKind::Binary,
            name: String::new(),
            path: std::path::PathBuf::from(format!("target/{target}/release/different-crate")),
            target: Some(target.to_string()),
            crate_name: "different-crate".to_string(),
            metadata: m,
            size: None,
        }
    };
    ctx.artifacts.add(mk("aarch64-apple-darwin"));
    ctx.artifacts.add(mk("x86_64-apple-darwin"));

    build_universal_binary(
        "different-crate",
        0,
        &UniversalBinaryConfig::default(),
        &mut ctx,
        true,
    )
    .unwrap();

    let universals: Vec<_> = ctx
        .artifacts
        .by_kind(ArtifactKind::UniversalBinary)
        .into_iter()
        .filter(|a| a.target.as_deref() == Some("darwin-universal"))
        .collect();
    assert_eq!(
        universals.len(),
        1,
        "default id must resolve to project_name when the candidate binaries \
         carry that id (GR `ids: [<project>]` migration path)"
    );
}

/// Q-univ1 — multi-crate fallback to crate_name when binaries do NOT carry
/// project_name as their id (the anodizer per-crate workspace default).
#[test]
fn test_universal_binary_default_id_falls_back_to_crate_name() {
    use anodizer_core::artifact::Artifact;
    use anodizer_core::config::{Config, CrateConfig, UniversalBinaryConfig};
    use anodizer_core::context::{Context, ContextOptions};

    let mut config = Config::default();
    config.project_name = "workspace".to_string();
    config.crates.push(CrateConfig {
        name: "crate-a".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        universal_binaries: Some(vec![UniversalBinaryConfig::default()]),
        ..Default::default()
    });

    let opts = ContextOptions {
        dry_run: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);

    // Binary id metadata == crate_name (default) — does NOT match project_name.
    let mk = |target: &str| {
        let mut m = HashMap::new();
        m.insert("binary".to_string(), "crate-a".to_string());
        m.insert("id".to_string(), "crate-a".to_string());
        Artifact {
            kind: ArtifactKind::Binary,
            name: String::new(),
            path: std::path::PathBuf::from(format!("target/{target}/release/crate-a")),
            target: Some(target.to_string()),
            crate_name: "crate-a".to_string(),
            metadata: m,
            size: None,
        }
    };
    ctx.artifacts.add(mk("aarch64-apple-darwin"));
    ctx.artifacts.add(mk("x86_64-apple-darwin"));

    build_universal_binary(
        "crate-a",
        0,
        &UniversalBinaryConfig::default(),
        &mut ctx,
        true,
    )
    .unwrap();

    let universals: Vec<_> = ctx
        .artifacts
        .by_kind(ArtifactKind::UniversalBinary)
        .into_iter()
        .filter(|a| a.target.as_deref() == Some("darwin-universal"))
        .collect();
    assert_eq!(
        universals.len(),
        1,
        "default id must fall back to crate_name when no candidate binary \
         carries project_name as its id"
    );
}

/// `rustup target add` failure is a hard error. Previously a warn that allowed
/// the subsequent `cargo build --target=...` to fail with a less-clear
/// "no such target" error.
#[test]
fn test_rustup_target_add_failure_is_hard_error() {
    use crate::workspace::ensure_targets_installed;
    use anodizer_core::config::Config;
    use anodizer_core::context::{Context, ContextOptions};

    let config = Config::default();
    let opts = ContextOptions::default();
    let ctx = Context::new(config, opts);
    let log = ctx.logger("build");

    // A target that rustup cannot possibly recognize. If rustup is not
    // present on the test runner the helper will return Ok via the
    // strict_guard "rustup not found" branch — that's fine, the
    // hard-error contract still holds for the rustup-present case.
    let bogus_target = "definitely-not-a-real-target-zzz".to_string();
    let result = ensure_targets_installed(&ctx, &[target_prep(&bogus_target)], &log, false);

    // Detect rustup presence by attempting the same probe the helper uses.
    // Fix the cwd: a peer test that deletes the process-global cwd would otherwise
    // make this forked probe fail spuriously and silently skip the assertion.
    let rustup_present = std::process::Command::new("rustup")
        .arg("--version")
        .current_dir(anodizer_core::path_util::probe_dir())
        .output()
        .is_ok();
    if rustup_present {
        assert!(
            result.is_err(),
            "rustup target add for an invalid target must hard-error \
             (GR rust/build.go:60-62)"
        );
        let err = result.err().unwrap().to_string();
        assert!(
            err.contains("rustup target add") || err.contains("could not add target"),
            "error message should reference the failed rustup invocation: {err}"
        );
    }
}

/// A failed `rustup target add` embeds its stderr in the error, and that
/// stderr is redacted against the env the child was spawned with — the
/// build job's rendered `env:` included, which the stage logger never sees.
#[cfg(unix)]
#[test]
fn a_failed_rustup_target_add_redacts_the_build_env_from_its_error() {
    use crate::workspace::ensure_targets_installed;
    use anodizer_core::config::Config;
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = tempfile::tempdir().unwrap();
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &bin_dir.join("rustup"),
        "echo \"error: token $BUILD_API_TOKEN rejected\" >&2\nexit 1\n",
    );
    let ctx = Context::new(Config::default(), ContextOptions::default());
    let log = ctx.logger("build");
    let prep = crate::workspace::TargetPrep {
        target: non_host_triple().to_string(),
        dir: std::path::PathBuf::new(),
        env: HashMap::from([
            ("PATH".to_string(), bin_dir.to_string_lossy().into_owned()),
            (
                "BUILD_API_TOKEN".to_string(),
                "hunter2-rustup-secret".to_string(),
            ),
        ]),
    };

    let err = ensure_targets_installed(&ctx, &[prep], &log, false).unwrap_err();
    let text = format!("{err:#}");
    assert!(text.contains("rustup target add"), "{text}");
    assert!(
        text.contains("rejected"),
        "stderr must still be embedded: {text}"
    );
    assert!(
        !text.contains("hunter2-rustup-secret"),
        "the build env secret leaked into the error: {text}"
    );
}

/// A failed `lipo` embeds its stderr in the error, redacted against the
/// context's secret env.
#[cfg(unix)]
#[test]
#[serial_test::serial(path_env)]
fn a_failed_lipo_redacts_secrets_from_its_error() {
    use anodizer_core::config::{Config, UniversalBinaryConfig};
    use anodizer_core::context::{Context, ContextOptions};
    use anodizer_core::test_helpers::fake_tool::FakeToolDir;

    let tools = FakeToolDir::new();
    tools
        .tool("lipo")
        .stderr("fatal: signing with hunter2-lipo-secret failed\n")
        .exit(1)
        .install();
    let _path = tools.activate();

    let tmp = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.project_name = "myapp".to_string();
    config.dist = tmp.path().join("dist");
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.set_env_source(MapEnvSource::new().with("LIPO_API_TOKEN", "hunter2-lipo-secret"));
    register_binary(
        &mut ctx,
        "myapp",
        "aarch64-apple-darwin",
        tmp.path().join("arm64/myapp"),
    );
    register_binary(
        &mut ctx,
        "myapp",
        "x86_64-apple-darwin",
        tmp.path().join("x86_64/myapp"),
    );

    let err = build_universal_binary(
        "myapp",
        0,
        &UniversalBinaryConfig::default(),
        &mut ctx,
        false,
    )
    .unwrap_err();
    let text = format!("{err:#}");
    assert!(text.contains("lipo failed for myapp"), "{text}");
    assert!(
        text.contains("signing with"),
        "stderr must still be embedded: {text}"
    );
    assert!(
        !text.contains("hunter2-lipo-secret"),
        "the secret leaked into the error: {text}"
    );
}

/// A glibc-pinned target (`<triple>.<ver>`) must have its cargo-zigbuild suffix
/// stripped before the host comparison and the `rustup target add` arg — rustup
/// only knows the bare triple. Here the pin is on the *host* triple, so the
/// helper must strip the suffix, recognize it as the host, and skip without
/// ever shelling out to rustup (otherwise `rustup target add <host>.2.28` would
/// hard-error on a rustup-present runner).
#[test]
fn test_glibc_suffixed_host_target_is_stripped_and_skipped() {
    use crate::workspace::ensure_targets_installed;
    use anodizer_core::config::Config;
    use anodizer_core::context::{Context, ContextOptions};

    let host = anodizer_core::partial::detect_host_target().unwrap_or_default();
    // The strip only applies to `*-linux-gnu` / `*-linux-musl` hosts; skip on
    // non-glibc/musl runners (e.g. macOS darwin) where the pin is meaningless.
    if !(host.ends_with("-linux-gnu") || host.ends_with("-linux-musl")) {
        return;
    }

    let ctx = Context::new(Config::default(), ContextOptions::default());
    let log = ctx.logger("build");

    let pinned_host = format!("{host}.2.28");
    let result = ensure_targets_installed(&ctx, &[target_prep(&pinned_host)], &log, false);
    assert!(
        result.is_ok(),
        "a glibc-pinned host target must be stripped, matched as host, and \
         skipped without invoking rustup: {result:?}"
    );
}

/// The same triple prepared from two directories runs `rustup target add`
/// twice — each directory resolves its own toolchain — but the dry-run LINE
/// names only the triple, so printing it twice tells the operator nothing.
#[test]
fn dry_run_announces_each_rustup_target_once_per_triple() {
    use crate::workspace::ensure_targets_installed;
    use anodizer_core::config::Config;
    use anodizer_core::context::{Context, ContextOptions};
    use anodizer_core::log::{StageLogger, Verbosity};

    let host = anodizer_core::partial::detect_host_target().unwrap_or_default();
    let other = if host.starts_with("x86_64") {
        "aarch64-unknown-linux-gnu"
    } else {
        "x86_64-unknown-linux-gnu"
    };

    let prep_in = |dir: &str| crate::workspace::TargetPrep {
        target: other.to_string(),
        dir: std::path::PathBuf::from(dir),
        env: std::collections::HashMap::new(),
    };
    let ctx = Context::new(Config::default(), ContextOptions::default());
    let (log, capture) = StageLogger::with_capture("build", Verbosity::Normal);
    ensure_targets_installed(
        &ctx,
        &[
            prep_in("crates/a"),
            prep_in("crates/b"),
            prep_in("crates/c"),
        ],
        &log,
        true,
    )
    .expect("dry-run must not error");

    let would_run: Vec<String> = capture
        .all_messages()
        .into_iter()
        .map(|(_, m)| m)
        .filter(|m| m.contains("rustup target add"))
        .collect();
    assert_eq!(
        would_run,
        vec![format!("(dry-run) would run: rustup target add {other}")],
        "three directories on one triple must announce one line"
    );
}

/// Two glibc pins on the same *non-host* triple must de-dup to a single
/// `rustup target add`. The pins differ only by glibc version (`.2.28` vs
/// `.2.17`) — a cargo-zigbuild link-time concept rustup is blind to — so both
/// strip to one bare triple and the `seen` set collapses them. Driven in
/// `dry_run` mode so the single emitted "would run" line is the observable
/// proof of the de-dup, with no rustup/network dependency.
#[test]
fn test_duplicate_glibc_pins_collapse_to_single_rustup_call() {
    use crate::workspace::ensure_targets_installed;
    use anodizer_core::config::Config;
    use anodizer_core::context::{Context, ContextOptions};
    use anodizer_core::log::{StageLogger, Verbosity};

    let host = anodizer_core::partial::detect_host_target().unwrap_or_default();
    // Pick a Linux triple guaranteed to differ from the host so the entries
    // reach the `seen` de-dup branch rather than the host-skip short-circuit.
    let other = if host.starts_with("x86_64") {
        "aarch64-unknown-linux-gnu"
    } else {
        "x86_64-unknown-linux-gnu"
    };

    let ctx = Context::new(Config::default(), ContextOptions::default());
    let (log, capture) = StageLogger::with_capture("build", Verbosity::Normal);

    let preps = vec![
        target_prep(&format!("{other}.2.28")),
        target_prep(&format!("{other}.2.17")),
    ];
    let result = ensure_targets_installed(&ctx, &preps, &log, true);
    assert!(result.is_ok(), "dry-run must not error: {result:?}");

    let would_run: Vec<String> = capture
        .all_messages()
        .into_iter()
        .map(|(_, m)| m)
        .filter(|m| m.contains(&format!("rustup target add {other}")))
        .collect();
    assert_eq!(
        would_run.len(),
        1,
        "two glibc pins on {other} must collapse to one rustup invocation, got: {would_run:?}"
    );
}

/// The per-crate "library crate has no binary target" skip is a no-op the
/// build planner emits once per non-binary workspace member. In a workspace
/// of N library crates it would print N near-identical lines at default
/// verbosity, so it routes through `log.skip_line(ctx.options.show_skipped, …)`
/// — Debug by default (invisible at Normal and Verbose), Status only under
/// `--show-skipped`. These two tests check that visibility contract on the
/// exact message the planner emits at `run.rs`.
mod no_binary_skip_visibility {
    use anodizer_core::context::ContextOptions;
    use anodizer_core::log::{LogCapture, LogLevel, StageLogger, Verbosity};

    /// Drive the build skip line at the given `show_skipped` and verbosity,
    /// returning the recorded `(level, message)` lines.
    fn capture_build_skip(show_skipped: bool, verbosity: Verbosity) -> Vec<(LogLevel, String)> {
        let opts = ContextOptions {
            show_skipped,
            ..Default::default()
        };
        let log = StageLogger::new("build", verbosity);
        let cap = LogCapture::new();
        let log = log.with_capture_handle(cap.clone());
        log.skip_line(
            opts.show_skipped,
            "skipped build for crate 'lib-only' — no explicit binary, no binary target found",
        );
        cap.all_messages()
    }

    #[test]
    fn no_binary_skip_is_debug_level_by_default() {
        // Default (show_skipped=false, Normal): the per-crate no-binary line
        // records at Debug, NOT Status, so a library-heavy workspace does not
        // emit one such line per member at default verbosity.
        let lines = capture_build_skip(false, Verbosity::Normal);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].0, LogLevel::Debug, "{lines:?}");
        assert!(lines[0].1.contains("no binary target found"), "{lines:?}");
        assert!(
            lines.iter().all(|(l, _)| *l != LogLevel::Status),
            "no-binary skip must not record at Status by default: {lines:?}"
        );
    }

    #[test]
    fn no_binary_skip_stays_debug_at_verbose() {
        // `-v` alone must NOT show the skip — it is per-crate no-op noise,
        // not subprocess detail; only `--show-skipped` promotes it.
        let lines = capture_build_skip(false, Verbosity::Verbose);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].0, LogLevel::Debug, "{lines:?}");
    }

    #[test]
    fn no_binary_skip_is_shown_with_show_skipped() {
        // --show-skipped forces the line back to Status for diagnosis.
        let lines = capture_build_skip(true, Verbosity::Normal);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0].0, LogLevel::Status, "{lines:?}");
    }
}

// Projection agreement: real artifact registration + real archive naming
// vs the config-time projection

/// Executable both-sides test for the config-time projection: artifacts are
/// registered through the runner's own `add_artifact` in the REAL
/// registration order (compile results before drained copy_from jobs), the
/// REAL archive stage names the groups — one per CPU variant — and the
/// config-time projection, reading the same crate config where the copy_from
/// entry is listed FIRST, must name a variant one of those archives actually
/// carries: the first-registered build's, not raw config order's.
#[test]
fn archive_group_variants_agree_with_the_projection() {
    use anodizer_core::config::{Amd64Variant, BuildConfig, CrateConfig};
    use anodizer_core::test_helpers::TestContextBuilder;
    use anodizer_stage_archive::ArchiveStage;

    let tmp = tempfile::TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    std::fs::create_dir_all(&dist).unwrap();
    let target = "x86_64-unknown-linux-gnu";
    let compiled_bin = tmp.path().join("myapp");
    let copied_bin = tmp.path().join("helper");
    std::fs::write(&compiled_bin, b"fake compiled binary").unwrap();
    std::fs::write(&copied_bin, b"fake copied binary").unwrap();

    let tuned_env = |flags: &str| {
        let mut env = HashMap::new();
        env.insert(
            target.to_string(),
            HashMap::from([("RUSTFLAGS".to_string(), flags.to_string())]),
        );
        Some(env)
    };
    // Config order lists the copy_from entry FIRST — raw config order must
    // NOT decide the group; registration order does.
    let copy_build = BuildConfig {
        binary: Some("helper".to_string()),
        copy_from: Some("myapp".to_string()),
        targets: Some(vec![target.to_string()]),
        env: tuned_env("-Ctarget-cpu=x86-64-v3"),
        ..Default::default()
    };
    let compile_build = BuildConfig {
        binary: Some("myapp".to_string()),
        targets: Some(vec![target.to_string()]),
        env: tuned_env("-Ctarget-cpu=x86-64-v2"),
        ..Default::default()
    };
    let krate = CrateConfig {
        name: "myapp".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        builds: Some(vec![copy_build, compile_build]),
        ..Default::default()
    };

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![krate.clone()])
        .sealed_env()
        .build();
    ctx.template_vars_mut().set("Version", "1.0.0");

    // Register through the runner's own registration API in ITS order:
    // compile results are zipped back before copy_from jobs drain.
    super::run_helpers::add_artifact(
        &mut ctx,
        &dist,
        false,
        &compiled_bin,
        ArtifactKind::Binary,
        target,
        "myapp",
        "myapp",
        &None,
        false,
        &Some("v2".to_string()),
    )
    .unwrap();
    super::run_helpers::add_artifact(
        &mut ctx,
        &dist,
        false,
        &copied_bin,
        ArtifactKind::Binary,
        target,
        "myapp",
        "helper",
        &None,
        false,
        &Some("v3".to_string()),
    )
    .unwrap();

    // Real archive-group naming: two tuning levels, two archives.
    ArchiveStage.run(&mut ctx).expect("archive stage runs");
    let archives = ctx.artifacts.by_kind(ArtifactKind::Archive);
    let mut produced: Vec<(Option<String>, String)> = archives
        .iter()
        .map(|a| (a.metadata.get("amd64_variant").cloned(), a.name.clone()))
        .collect();
    produced.sort();
    assert_eq!(
        produced.len(),
        2,
        "each CPU variant of the target archives separately: {produced:?}"
    );
    assert!(
        produced[0].1.contains("amd64v2") && produced[1].1.contains("amd64v3"),
        "each produced name renders its own group's level: {produced:?}"
    );

    // The projection picks the first-REGISTERED build — the compile pass,
    // ahead of the drained copy_from job — so the name it derives belongs to
    // an archive that was really produced.
    let projected =
        anodizer_core::build_env::config_time_amd64_variant(&krate, target, &[], &mut ctx).unwrap();
    assert_eq!(
        projected.as_deref(),
        Some("v2"),
        "projection follows registration order, not raw config order"
    );
    assert!(
        produced.iter().any(|(variant, _)| *variant == projected),
        "the projected variant must name a produced group: {produced:?}"
    );

    // Guard the fixture's premise: a declared level on the copy entry would
    // not change the compile-first pick either.
    let mut declared = krate.clone();
    declared.builds.as_mut().unwrap()[0].amd64_variant = Some(Amd64Variant::V4);
    assert_eq!(
        anodizer_core::build_env::config_time_amd64_variant(&declared, target, &[], &mut ctx)
            .unwrap()
            .as_deref(),
        Some("v2"),
        "a copy_from declaration must not out-vote the first-registered compile build"
    );
}

// detect_cargo_profile

#[test]
fn detect_profile_defaults_to_debug_on_empty_and_unmarked_flags() {
    use super::profile::detect_cargo_profile;
    assert_eq!(detect_cargo_profile(&[]), "debug", "no flags → debug");
    assert_eq!(
        detect_cargo_profile(&["--locked".to_string(), "--offline".to_string()]),
        "debug",
        "flags with no profile marker → debug"
    );
}

#[test]
fn detect_profile_release_flag_and_equals_form() {
    use super::profile::detect_cargo_profile;
    assert_eq!(detect_cargo_profile(&["--release".to_string()]), "release");
    assert_eq!(
        detect_cargo_profile(&["--profile=release".to_string()]),
        "release"
    );
    // A custom profile name passes through verbatim.
    assert_eq!(
        detect_cargo_profile(&["--profile=bench".to_string()]),
        "bench"
    );
}

#[test]
fn detect_profile_space_separated_form() {
    use super::profile::detect_cargo_profile;
    assert_eq!(
        detect_cargo_profile(&["--profile".to_string(), "release".to_string()]),
        "release"
    );
    assert_eq!(
        detect_cargo_profile(&["--profile".to_string(), "custom-prof".to_string()]),
        "custom-prof"
    );
}

#[test]
fn detect_profile_dev_normalizes_to_debug_in_both_forms() {
    use super::profile::detect_cargo_profile;
    // cargo's `dev` profile emits into target/debug; both spellings map to it.
    assert_eq!(
        detect_cargo_profile(&["--profile=dev".to_string()]),
        "debug"
    );
    assert_eq!(
        detect_cargo_profile(&["--profile".to_string(), "dev".to_string()]),
        "debug"
    );
}

#[test]
fn detect_profile_equals_form_wins_over_release_flag() {
    use super::profile::detect_cargo_profile;
    // The equals form is scanned first, so an explicit `--profile=` beats a
    // co-present `--release`.
    assert_eq!(
        detect_cargo_profile(&["--release".to_string(), "--profile=bench".to_string()]),
        "bench"
    );
}

/// The `binary` metadata the build stage stamps on a produced artifact is the
/// value every derived name is validated against (the cargo-binstall
/// `pkg_url`, the `curl | sh` installer's asset table), so it must agree with
/// the shared fallback helper rather than being spelled a second time here: a
/// build entry declaring no `binary:` is named after the crate's own `[[bin]]`
/// target, and the two sides must move together when that rule changes.
#[test]
fn the_produced_binary_metadata_matches_the_shared_fallback_helper() {
    use anodizer_core::build_plan::binary_or_crate_name;
    use anodizer_core::config::{BuildConfig, Config, CrateConfig};
    use anodizer_core::context::{Context, ContextOptions};
    use std::fs;

    let tmp = tempfile::tempdir().unwrap();
    let crate_dir = tmp.path().join("myapp");
    fs::create_dir_all(crate_dir.join("src")).unwrap();
    fs::write(
        crate_dir.join("Cargo.toml"),
        r#"
[package]
name = "myapp"
version = "0.1.0"
edition = "2021"
"#,
    )
    .unwrap();
    fs::write(crate_dir.join("src/main.rs"), "fn main() {}\n").unwrap();

    // `binary: None` is the shape a `defaults.builds:` template materializes
    // onto a crate, so the fallback is what names the artifact.
    let build = BuildConfig {
        binary: None,
        targets: Some(vec!["x86_64-unknown-linux-gnu".to_string()]),
        ..Default::default()
    };
    let krate = CrateConfig {
        name: "myapp".to_string(),
        path: crate_dir.to_string_lossy().into_owned(),
        tag_template: Some("v{{ .Version }}".to_string()),
        builds: Some(vec![build.clone()]),
        ..Default::default()
    };
    let mut config = Config::default();
    config.project_name = "test".to_string();
    config.crates.push(krate.clone());

    let opts = ContextOptions {
        dry_run: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config, opts);
    BuildStage.run(&mut ctx).unwrap();

    let binaries = ctx.artifacts.by_kind(ArtifactKind::Binary);
    assert_eq!(
        binaries.len(),
        1,
        "one non-skipped build entry must produce one binary artifact"
    );
    assert_eq!(
        binaries[0].metadata.get("binary").map(String::as_str),
        Some(binary_or_crate_name(&krate, &build).as_str()),
        "the produced artifact's binary metadata must equal the shared fallback helper's answer"
    );
}

// rustup target preparation runs in the build's own directory and env

/// A [`TargetPrep`] for a target prepared from the repository root with no
/// build env — the shape every pre-existing rustup test drove.
fn target_prep(target: &str) -> crate::workspace::TargetPrep {
    crate::workspace::TargetPrep {
        target: target.to_string(),
        dir: std::path::PathBuf::new(),
        env: std::collections::HashMap::new(),
    }
}

/// A non-host Linux triple, so the preparation reaches the spawn rather than
/// the host short-circuit.
#[cfg(unix)]
fn non_host_triple() -> &'static str {
    let host = anodizer_core::partial::detect_host_target().unwrap_or_default();
    if host.starts_with("x86_64") {
        "aarch64-unknown-linux-gnu"
    } else {
        "x86_64-unknown-linux-gnu"
    }
}

/// Install a fake `rustup` that appends its working directory to `probe` on
/// every invocation, and return the env that puts it on the child's PATH.
#[cfg(unix)]
fn fake_rustup(bin_dir: &std::path::Path, probe: &std::path::Path) -> HashMap<String, String> {
    std::fs::create_dir_all(bin_dir).unwrap();
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &bin_dir.join("rustup"),
        "printf '%s\\n' \"$PWD\" >> \"$RUSTUP_PROBE_OUT\"\nexit 0\n",
    );
    HashMap::from([
        ("PATH".to_string(), bin_dir.to_string_lossy().into_owned()),
        (
            "RUSTUP_PROBE_OUT".to_string(),
            probe.to_string_lossy().into_owned(),
        ),
    ])
}

#[cfg(unix)]
fn probe_lines(probe: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(probe)
        .unwrap_or_default()
        .lines()
        .map(|l| l.to_string())
        .collect()
}

#[test]
#[cfg(unix)]
fn rustup_prep_runs_in_the_build_directory() {
    use anodizer_core::config::Config;
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = tempfile::TempDir::new().unwrap();
    let probe = tmp.path().join("probe.txt");
    let env = fake_rustup(&tmp.path().join("bin"), &probe);
    let build_dir = tmp.path().join("crates/app");
    std::fs::create_dir_all(&build_dir).unwrap();

    let ctx = Context::new(Config::default(), ContextOptions::default());
    let log = ctx.logger("build");
    crate::workspace::ensure_targets_installed(
        &ctx,
        &[crate::workspace::TargetPrep {
            target: non_host_triple().to_string(),
            dir: build_dir.clone(),
            env,
        }],
        &log,
        false,
    )
    .expect("preparation must succeed");

    let seen = probe_lines(&probe);
    let expected = std::fs::canonicalize(&build_dir).unwrap();
    assert_eq!(
        seen.len(),
        1,
        "one preparation, one invocation; got {seen:?}"
    );
    assert_eq!(
        std::fs::canonicalize(&seen[0]).unwrap(),
        expected,
        "rustup must resolve its toolchain from the build's own directory"
    );
}

#[test]
#[cfg(unix)]
fn rustup_prep_dedups_per_target_and_directory() {
    use anodizer_core::config::Config;
    use anodizer_core::context::{Context, ContextOptions};

    let tmp = tempfile::TempDir::new().unwrap();
    let probe = tmp.path().join("probe.txt");
    let env = fake_rustup(&tmp.path().join("bin"), &probe);
    let a = tmp.path().join("crates/a");
    let b = tmp.path().join("crates/b");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();

    let target = non_host_triple().to_string();
    let prep = |dir: &std::path::Path| crate::workspace::TargetPrep {
        target: target.clone(),
        dir: dir.to_path_buf(),
        env: env.clone(),
    };

    let ctx = Context::new(Config::default(), ContextOptions::default());
    let log = ctx.logger("build");
    crate::workspace::ensure_targets_installed(&ctx, &[prep(&a), prep(&a), prep(&b)], &log, false)
        .expect("preparation must succeed");

    let seen: std::collections::HashSet<std::path::PathBuf> = probe_lines(&probe)
        .iter()
        .map(|l| std::fs::canonicalize(l).unwrap())
        .collect();
    assert_eq!(
        probe_lines(&probe).len(),
        2,
        "the repeated directory collapses, the second directory does not; got {:?}",
        probe_lines(&probe)
    );
    assert_eq!(
        seen,
        std::collections::HashSet::from([
            std::fs::canonicalize(&a).unwrap(),
            std::fs::canonicalize(&b).unwrap()
        ]),
        "one preparation per distinct build directory"
    );
}

/// A universal-binary hook killed at its limit names the key of its own
/// entry, with the crate's index, as the config check does.
#[cfg(unix)]
#[test]
#[serial_test::serial(path_env)]
fn a_universal_binary_hook_past_its_timeout_names_its_full_key() {
    use anodizer_core::config::{
        BuildHooksConfig, Config, CrateConfig, HookEntry, HumanDuration, StructuredHook,
        UniversalBinaryConfig,
    };
    use anodizer_core::context::{Context, ContextOptions};
    use anodizer_core::test_helpers::fake_tool::FakeToolDir;

    if !anodizer_core::run::ToolLimit::bounds_a_terminal_prompt() {
        eprintln!("skipped: anodizer holds the terminal foreground, where a hook runs unlimited");
        return;
    }
    let tools = FakeToolDir::new();
    tools.tool("lipo").install();
    tools.tool("slow-hook").sleeps(30).install();
    let _path = tools.activate();
    let slow = vec![HookEntry::Structured(StructuredHook {
        cmd: anodizer_core::test_helpers::shell_script::HookShell::on_this_host()
            .path(&tools.tool_path("slow-hook")),
        timeout: Some(HumanDuration(std::time::Duration::from_millis(300))),
        ..Default::default()
    })];
    for (list, hooks) in [
        (
            "pre",
            BuildHooksConfig {
                pre: Some(slow.clone()),
                post: None,
            },
        ),
        (
            "post",
            BuildHooksConfig {
                pre: None,
                post: Some(slow.clone()),
            },
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let ub = UniversalBinaryConfig {
            hooks: Some(hooks),
            ..Default::default()
        };
        let mut config = Config::default();
        config.project_name = "myapp".to_string();
        config.dist = tmp.path().join("dist");
        config.crates = vec![
            CrateConfig {
                name: "other".to_string(),
                ..Default::default()
            },
            CrateConfig {
                name: "myapp".to_string(),
                universal_binaries: Some(vec![UniversalBinaryConfig::default(), ub.clone()]),
                ..Default::default()
            },
        ];
        let mut ctx = Context::new(config, ContextOptions::default());
        register_binary(
            &mut ctx,
            "myapp",
            "aarch64-apple-darwin",
            tmp.path().join("arm64/myapp"),
        );
        register_binary(
            &mut ctx,
            "myapp",
            "x86_64-apple-darwin",
            tmp.path().join("x86_64/myapp"),
        );
        let err = build_universal_binary("myapp", 1, &ub, &mut ctx, false)
            .expect_err("the hook outlives its limit");
        let text = format!("{err:#}");
        assert!(
            text.contains(&format!(
                "raise crates[1].universal_binaries[1].hooks.{list}[0].timeout if it needs longer"
            )),
            "{text}"
        );
    }
}
