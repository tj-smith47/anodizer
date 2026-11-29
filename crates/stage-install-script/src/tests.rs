use std::path::Path;

use anodizer_core::artifact::ArtifactKind;
use anodizer_core::config::{
    ArchiveConfig, ArchivesConfig, BuildConfig, ChecksumConfig, Config, CrateConfig, Defaults,
    FormatOverride, InstallScriptConfig,
};
use anodizer_core::context::{Context, ContextOptions};

use super::*;

/// The six lockstep triples the fixture project releases — the standard
/// linux/darwin/windows × amd64/arm64 matrix.
const FIXTURE_TARGETS: &[&str] = &[
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
    "x86_64-pc-windows-msvc",
    "aarch64-pc-windows-msvc",
];

/// Build a `Context` shaped like a real single-flagship-crate release: one
/// crate named `myapp` that builds the `myapp` binary and ships a `tar.gz`
/// archive (`zip` on windows), targeting [`FIXTURE_TARGETS`]. The rebuilt stage
/// derives everything from this configured intent — it never reads produced
/// `Archive` artifacts — so the fixture registers none.
fn install_ctx(dist: &Path, cfg: InstallScriptConfig) -> Context {
    install_ctx_with(dist, cfg, "v{{ Version }}", None, None)
}

/// [`install_ctx`] with an overridable crate `tag_template`, archive
/// `name_template` and archive `formats`.
fn install_ctx_with(
    dist: &Path,
    cfg: InstallScriptConfig,
    tag_template: &str,
    name_template: Option<&str>,
    formats: Option<&[&str]>,
) -> Context {
    let primary = ArchiveConfig {
        id: Some("myapp".to_string()),
        name_template: name_template.map(str::to_string),
        formats: Some(
            formats
                .unwrap_or(&["tar.gz"])
                .iter()
                .map(|f| f.to_string())
                .collect(),
        ),
        format_overrides: Some(vec![FormatOverride {
            os: "windows".to_string(),
            formats: Some(vec!["zip".to_string()]),
        }]),
        ids: Some(vec!["myapp".to_string()]),
        ..Default::default()
    };
    let crate_cfg = CrateConfig {
        name: "myapp".to_string(),
        path: "crates/cli".to_string(),
        tag_template: Some(tag_template.to_string()),
        builds: Some(vec![BuildConfig {
            id: Some("myapp".to_string()),
            binary: Some("myapp".to_string()),
            ..Default::default()
        }]),
        archives: ArchivesConfig::Configs(vec![primary]),
        ..Default::default()
    };
    let config = Config {
        project_name: "myapp".to_string(),
        dist: dist.to_path_buf(),
        install_scripts: vec![cfg],
        defaults: Some(Defaults {
            targets: Some(FIXTURE_TARGETS.iter().map(|s| s.to_string()).collect()),
            ..Default::default()
        }),
        crates: vec![crate_cfg],
        ..Default::default()
    };

    let mut ctx = Context::new(config, ContextOptions::default());
    // Variant derivation consults the process env; seal so a stray exported
    // RUSTFLAGS cannot perturb the fixture asset names.
    ctx.set_env_source(anodizer_core::MapEnvSource::new());
    ctx.template_vars_mut().set("ProjectName", "myapp");
    ctx.template_vars_mut().set("Version", "1.2.3");
    ctx
}

/// Run the stage and return the produced script text for `filename`.
fn run_and_read(dist: &Path, cfg: InstallScriptConfig, filename: &str) -> String {
    let mut ctx = install_ctx(dist, cfg);
    InstallScriptStage.run(&mut ctx).expect("stage run");
    std::fs::read_to_string(dist.join(filename)).expect("read produced script")
}

fn default_cfg() -> InstallScriptConfig {
    InstallScriptConfig {
        repo: Some("acme/tool".to_string()),
        ..Default::default()
    }
}

// Engine-derived case tables

#[test]
fn bakes_engine_asset_and_detect_cases() {
    let tmp = tempfile::tempdir().unwrap();
    let script = run_and_read(tmp.path(), default_cfg(), "install.sh");

    // Asset arms are the engine's `os-arch)` / `ARCHIVE="..."` shape, carrying
    // the `${version}` placeholder (NOT the concrete 1.2.3) and the default
    // underscore name template — so the same script serves any release the
    // user pins via VERSION=.
    assert!(
        script.contains(r#"ARCHIVE="myapp_${version}_linux_amd64.tar.gz""#),
        "engine linux-amd64 asset arm missing:\n{script}"
    );
    assert!(script.contains(r#"ARCHIVE="myapp_${version}_darwin_arm64.tar.gz""#));
    // windows uses the format_override → zip.
    assert!(script.contains(r#"ARCHIVE="myapp_${version}_windows_amd64.zip""#));
    // The concrete release version must never leak into the asset arms.
    assert!(
        !script.contains("myapp_1.2.3_linux_amd64"),
        "concrete version must be replaced by ${{version}}"
    );

    // Engine `uname` detection arms, not a hand-rolled shell mapping.
    assert!(script.contains(r#"Linux*) echo "linux" ;;"#));
    assert!(script.contains(r#"Darwin*) echo "darwin" ;;"#));
    assert!(script.contains(r#"MINGW*|MSYS*|CYGWIN*) echo "windows" ;;"#));
    assert!(script.contains(r#"x86_64|amd64) echo "amd64" ;;"#));
    assert!(script.contains(r#"aarch64|arm64) echo "arm64" ;;"#));

    // Supported-platform list for the fallthrough error path.
    assert!(script.contains(
        "supported: darwin-amd64 darwin-arm64 linux-amd64 linux-arm64 windows-amd64 windows-arm64"
    ));

    // Derived repo + default checksums filename (version-templated).
    assert!(script.contains(r#"REPO="acme/tool""#));
    assert!(script.contains(r#"CHECKSUMS="myapp_${version}_checksums.txt""#));
    // Default binary list is the project name.
    assert!(script.contains(r#"BINARIES="myapp""#));
    // Default base_url + tag prefix.
    assert!(script.contains(r#"BASE_URL="https://github.com""#));
    assert!(script.contains(r#"tag="v${version}""#));
    assert!(script.contains(r#"VERIFY_CHECKSUM="true""#));
}

#[test]
fn deterministic_across_runs() {
    let tmp = tempfile::tempdir().unwrap();
    let first = run_and_read(tmp.path(), default_cfg(), "install.sh");
    let second = run_and_read(tmp.path(), default_cfg(), "install.sh");
    assert_eq!(first, second, "script must be byte-identical across runs");
}

#[test]
fn honors_filename_install_dir_and_binaries_overrides() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = InstallScriptConfig {
        repo: Some("acme/tool".to_string()),
        filename: Some("get.sh".to_string()),
        install_dir: Some("/opt/acme/bin".to_string()),
        binaries: Some(vec!["acme".to_string(), "acme-helper".to_string()]),
        ..Default::default()
    };
    let script = run_and_read(tmp.path(), cfg, "get.sh");
    assert!(script.contains(r#"INSTALL_DIR="${INSTALL_DIR:-/opt/acme/bin}""#));
    assert!(script.contains(r#"BINARIES="acme acme-helper""#));
    // The default install.sh must NOT exist — only the override filename.
    assert!(!tmp.path().join("install.sh").exists());
}

/// The `--help` text names the asset a user actually downloads. `$0` cannot
/// supply it: the documented invocation is `curl … | sh`, where `$0` is the
/// shell, so the usage line would print `sh sh` and a download URL ending in
/// `/download/sh`.
#[test]
fn usage_text_names_the_real_script_file() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = InstallScriptConfig {
        repo: Some("acme/tool".to_string()),
        filename: Some("get.sh".to_string()),
        ..Default::default()
    };
    let script = run_and_read(tmp.path(), cfg, "get.sh");
    assert!(
        script.contains("  sh get.sh [--help]"),
        "usage must name the script file: {script}"
    );
    assert!(
        script.contains("/releases/latest/download/get.sh | sh"),
        "the curl line must name the script file: {script}"
    );
    assert!(
        !script.contains("${0##*/}"),
        "no usage line may derive the name from $0: {script}"
    );
}

#[test]
fn base_url_override_appears_in_urls() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = InstallScriptConfig {
        repo: Some("acme/tool".to_string()),
        base_url: Some("https://ghe.example.com".to_string()),
        ..Default::default()
    };
    let script = run_and_read(tmp.path(), cfg, "install.sh");
    assert!(script.contains(r#"BASE_URL="https://ghe.example.com""#));
    // A trailing slash on the configured base_url is trimmed so the runtime
    // `$BASE_URL/$REPO/...` join never doubles up.
    let cfg_slash = InstallScriptConfig {
        repo: Some("acme/tool".to_string()),
        base_url: Some("https://ghe.example.com/".to_string()),
        filename: Some("slash.sh".to_string()),
        ..Default::default()
    };
    let script2 = run_and_read(tmp.path(), cfg_slash, "slash.sh");
    assert!(script2.contains(r#"BASE_URL="https://ghe.example.com""#));
}

#[test]
fn verify_checksum_false_bakes_disabled_gate() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = InstallScriptConfig {
        repo: Some("acme/tool".to_string()),
        verify_checksum: Some(false),
        ..Default::default()
    };
    let script = run_and_read(tmp.path(), cfg, "install.sh");
    assert!(script.contains(r#"VERIFY_CHECKSUM="false""#));
    // The sha256 block is gated on the flag, so with it false the checksum
    // step is skipped at run time (proven end-to-end below).
    assert!(script.contains(r#"if [ "$VERIFY_CHECKSUM" = "true" ]; then"#));
}

#[test]
fn non_v_tag_prefix_is_derived_from_crate_tag_template() {
    let tmp = tempfile::tempdir().unwrap();
    let mut ctx = install_ctx_with(
        tmp.path(),
        InstallScriptConfig {
            repo: Some("acme/tool".to_string()),
            ..Default::default()
        },
        "release-{{ Version }}",
        None,
        None,
    );
    InstallScriptStage.run(&mut ctx).expect("stage run");
    let script = std::fs::read_to_string(tmp.path().join("install.sh")).unwrap();
    // The tag prefix comes from the flagship crate's tag_template, not a
    // hardcoded `v`: `tag="${TAG_PREFIX}${version}"` → `release-${version}`.
    assert!(
        script.contains(r#"tag="release-${version}""#),
        "tag must use the crate's non-v prefix:\n{script}"
    );
    // The bare-version derivation strips the SAME prefix from VERSION.
    assert!(script.contains(r#"version="${VERSION#release-}""#));
}

#[test]
fn bare_version_tag_template_yields_empty_prefix() {
    let tmp = tempfile::tempdir().unwrap();
    let mut ctx = install_ctx_with(tmp.path(), default_cfg(), "{{ Version }}", None, None);
    InstallScriptStage.run(&mut ctx).expect("stage run");
    let script = std::fs::read_to_string(tmp.path().join("install.sh")).unwrap();
    // A bare-version tag template strips to an empty prefix, so the script
    // reconstructs the tag as the bare version.
    assert!(
        script.contains(r#"tag="${version}""#),
        "bare `{{{{ Version }}}}` tag template → empty prefix:\n{script}"
    );
}

/// A version-INFIX tag template (text after the version) cannot be inverted by
/// a `curl | sh` installer that reconstructs the tag from a runtime version, so
/// the stage must fail loudly instead of baking a broken `tag=` line.
#[test]
fn version_infix_tag_template_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let mut ctx = install_ctx_with(
        tmp.path(),
        default_cfg(),
        "{{ Version }}-stable",
        None,
        None,
    );
    let err = InstallScriptStage.run(&mut ctx).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("must end with the version"),
        "expected a version-infix rejection, got: {msg}"
    );
}

/// The installer resolves the newest STABLE release at runtime, so a rolling
/// `nightly.tag_name` must not reach the tag it bakes in: taking that rung
/// would emit `tag="edge"` for a script that reconstructs `v${version}`.
#[test]
fn a_rolling_nightly_tag_name_does_not_reach_the_installer() {
    let tmp = tempfile::tempdir().unwrap();
    let mut ctx = install_ctx_with(tmp.path(), default_cfg(), "v{{ Version }}", None, None);
    ctx.options.nightly = true;
    ctx.config.nightly = Some(anodizer_core::config::NightlyConfig {
        tag_name: Some("edge".to_string()),
        ..Default::default()
    });
    InstallScriptStage.run(&mut ctx).expect("stage run");
    let script = std::fs::read_to_string(tmp.path().join("install.sh")).expect("read script");
    assert!(
        script.contains(r#"tag="v${version}""#),
        "the installer must keep pointing at the stable tag family:\n{script}"
    );
}

/// install-script renders the checksums `name_template` with `CrateName` set
/// to the release owner, the crate whose combined file the checksum stage
/// writes under the same `CrateName`, so the filename it bakes is the file
/// the release carries; a `CrateName` left over from another stage is not
/// read.
#[test]
fn checksums_filename_uses_the_crate_name_the_checksum_stage_renders() {
    let tmp = tempfile::tempdir().unwrap();
    let mut ctx = install_ctx(tmp.path(), default_cfg());
    ctx.config.crates[0].checksum = Some(ChecksumConfig {
        name_template: Some("{{ ProjectName }}-{{ CrateName }}-sums.txt".to_string()),
        ..Default::default()
    });
    ctx.template_vars_mut().set("CrateName", "ambient-crate");
    InstallScriptStage.run(&mut ctx).expect("stage run");
    let script = std::fs::read_to_string(tmp.path().join("install.sh")).unwrap();
    assert!(
        script.contains(r#"CHECKSUMS="myapp-myapp-sums.txt""#),
        "checksums filename must name the release owner's crate:\n{script}"
    );
    assert_eq!(
        ctx.template_vars().get("CrateName").map(String::as_str),
        Some("ambient-crate"),
        "the stage restores the run's CrateName"
    );
}

/// Free-text metadata (name / description) carrying shell metacharacters and
/// newlines is escaped for its context: the script still passes `sh -n`, the
/// double-quoted `@NAME@` sites get backslash-escaped `"`/`$`, and a multi-line
/// description collapses to a single comment line.
#[cfg(unix)]
#[test]
fn metadata_is_shell_escaped_and_sh_valid() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = InstallScriptConfig {
        repo: Some("acme/tool".to_string()),
        name: Some("my\"app$X".to_string()),
        description: Some("line one\nline two".to_string()),
        ..Default::default()
    };
    let script = run_and_read(tmp.path(), cfg, "install.sh");

    let status = std::process::Command::new("sh")
        .arg("-n")
        .arg(tmp.path().join("install.sh"))
        .status()
        .expect("spawn sh -n");
    assert!(
        status.success(),
        "escaped metadata must keep install.sh valid POSIX sh:\n{script}"
    );
    // `info()` bakes @NAME@ into a double-quoted string — the `"` and `$` must
    // be backslash-escaped so they cannot break out / expand.
    assert!(
        script.contains(r#"my\"app\$X-install: $*"#),
        "name must be shell-dq-escaped inside the info string:\n{script}"
    );
    // The multi-line description must collapse to a single comment line.
    assert!(
        script.contains("# my\\\"app\\$X — line one line two"),
        "description newline must be sanitized to a single comment line:\n{script}"
    );
}

#[test]
fn no_flagship_crate_skips_with_status() {
    // A pure-library workspace: no crate builds the `myapp` binary, so the
    // installer has nothing to fetch and must step aside (no install.sh).
    let tmp = tempfile::tempdir().unwrap();
    let config = Config {
        project_name: "myapp".to_string(),
        dist: tmp.path().to_path_buf(),
        install_scripts: vec![default_cfg()],
        crates: vec![CrateConfig {
            name: "myapp-core".to_string(),
            path: "crates/core".to_string(),
            tag_template: Some("v{{ Version }}".to_string()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("ProjectName", "myapp");
    ctx.template_vars_mut().set("Version", "1.2.3");
    InstallScriptStage.run(&mut ctx).expect("stage run");
    assert!(!tmp.path().join("install.sh").exists());
    assert!(
        ctx.artifacts
            .by_kind(ArtifactKind::InstallScript)
            .is_empty()
    );
}

// Shell shape guards

#[test]
fn starts_with_shebang_and_has_no_bashisms() {
    let tmp = tempfile::tempdir().unwrap();
    let script = run_and_read(tmp.path(), default_cfg(), "install.sh");
    assert!(script.starts_with("#!/bin/sh\nset -eu\n"));
    // No bash-only constructs. `[[ ` / ` ]]` carry a space so they match the
    // bash test keyword, not the POSIX `[[:space:]]` bracket class in sed.
    for bashism in [
        "[[ ",
        " ]]",
        "function ",
        "local ",
        "declare ",
        "pipefail",
        "$RANDOM",
    ] {
        assert!(
            !script.contains(bashism),
            "generated script must not contain bashism {bashism:?}"
        );
    }
    // No wall-clock / nondeterministic tokens.
    assert!(!script.contains("$(date"));
}

/// Regression lock for the `set -u` ordering bug: the checksums filename embeds
/// `${version}`, so its assignment MUST appear only *after* `version` is
/// resolved. If `CHECKSUMS=` ever migrates back above the `version=` line,
/// every `curl | sh` run aborts with "version: parameter not set" — a failure
/// no string-content assertion catches, but a positional one does.
#[test]
fn checksums_assignment_follows_version_resolution() {
    let tmp = tempfile::tempdir().unwrap();
    let script = run_and_read(tmp.path(), default_cfg(), "install.sh");

    let version_pos = script
        .find(r#"version="${VERSION#"#)
        .expect("version resolution present");
    let checksums_pos = script
        .find(r#"CHECKSUMS=""#)
        .expect("checksums assignment present");
    assert!(
        version_pos < checksums_pos,
        "CHECKSUMS= (which references ${{version}}) must be assigned AFTER the \
         version= resolution — under `set -u` an earlier assignment aborts \
         every run with 'version: parameter not set'"
    );
}

/// The generated script must be valid POSIX `sh` — a syntax slip (or a stray
/// bashism the string checks miss) shows up here as a non-zero `sh -n`.
#[cfg(unix)]
#[test]
fn script_passes_sh_syntax_check() {
    let tmp = tempfile::tempdir().unwrap();
    run_and_read(tmp.path(), default_cfg(), "install.sh");
    let status = std::process::Command::new("sh")
        .arg("-n")
        .arg(tmp.path().join("install.sh"))
        .status()
        .expect("spawn sh -n");
    assert!(status.success(), "generated install.sh failed `sh -n`");
}

// Artifact + config plumbing

#[test]
fn registers_install_script_artifact() {
    let tmp = tempfile::tempdir().unwrap();
    let mut ctx = install_ctx(tmp.path(), default_cfg());
    InstallScriptStage.run(&mut ctx).expect("stage run");
    let produced = ctx.artifacts.by_kind(ArtifactKind::InstallScript);
    assert_eq!(produced.len(), 1);
    assert_eq!(produced[0].name, "install.sh");
    assert_eq!(
        produced[0].metadata.get("id").map(String::as_str),
        Some("default")
    );
}

#[test]
fn install_script_is_a_checksummed_and_signed_subject() {
    // The installer must be checksummed AND signed like makeself, so its
    // kind must be a primary subject kind.
    assert!(
        anodizer_core::artifact::primary_subject_kinds().contains(&ArtifactKind::InstallScript),
        "InstallScript must be a checksum/sign subject kind"
    );
}

#[test]
fn empty_config_is_noop() {
    let tmp = tempfile::tempdir().unwrap();
    let config = Config {
        project_name: "myapp".to_string(),
        dist: tmp.path().to_path_buf(),
        // No install_scripts configured.
        ..Default::default()
    };
    let mut ctx = Context::new(config, ContextOptions::default());
    ctx.template_vars_mut().set("Version", "1.2.3");

    InstallScriptStage.run(&mut ctx).expect("noop run");
    assert!(!tmp.path().join("install.sh").exists());
    assert!(
        ctx.artifacts
            .by_kind(ArtifactKind::InstallScript)
            .is_empty()
    );
}

#[test]
fn derives_repo_from_git_remote() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_dir = tempfile::tempdir().unwrap();
    // A minimal git repo with an origin remote for owner/name derivation.
    anodizer_core::test_helpers::init_git_repo_with_commits(repo_dir.path(), &["initial"]);
    assert!(
        anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = std::process::Command::new("git");
                cmd.args(["remote", "add", "origin", "git@github.com:acme/widget.git"])
                    .current_dir(repo_dir.path());
                cmd
            },
            "git",
        )
        .status
        .success(),
        "add remote"
    );

    // No repo: on the config → must derive from the remote.
    let mut ctx = install_ctx(tmp.path(), InstallScriptConfig::default());
    ctx.options.project_root = Some(repo_dir.path().to_path_buf());
    InstallScriptStage.run(&mut ctx).expect("stage run");

    let script = std::fs::read_to_string(tmp.path().join("install.sh")).unwrap();
    assert!(
        script.contains(r#"REPO="acme/widget""#),
        "repo must be derived from git origin remote"
    );
}

#[test]
fn config_roundtrip_single_object() {
    // A single mapping under `install_scripts:` deserializes to a one-element
    // vec via the custom visitor.
    let yaml = "project_name: myapp\ninstall_scripts:\n  id: solo\n  binaries: [acme]\n";
    let config: Config = serde_yaml_ng::from_str(yaml).expect("valid single-object config");
    assert_eq!(config.install_scripts.len(), 1);
    assert_eq!(config.install_scripts[0].id.as_deref(), Some("solo"));
    assert_eq!(
        config.install_scripts[0].binaries.as_deref(),
        Some(["acme".to_string()].as_slice())
    );
}

#[test]
fn config_roundtrip_array() {
    // An array under `install_scripts:` deserializes to a multi-element vec.
    let yaml = "project_name: myapp\ninstall_scripts:\n  - id: a\n  - id: b\n";
    let config: Config = serde_yaml_ng::from_str(yaml).expect("valid array config");
    assert_eq!(config.install_scripts.len(), 2);
    assert_eq!(config.install_scripts[0].id.as_deref(), Some("a"));
    assert_eq!(config.install_scripts[1].id.as_deref(), Some("b"));
}

#[test]
fn config_rejects_unknown_field() {
    // deny_unknown_fields must reject a typo'd key.
    let yaml = "install_scripts:\n  id: x\n  bogus: 1\n";
    assert!(serde_yaml_ng::from_str::<Config>(yaml).is_err());
}

#[test]
fn config_skip_accepts_bool_and_template() {
    let yaml = "install_scripts:\n  id: x\n  skip: true\n";
    let config: Config = serde_yaml_ng::from_str(yaml).expect("bool skip");
    assert!(config.install_scripts[0].skip.is_some());

    let yaml = "install_scripts:\n  id: x\n  skip: \"{{ .IsSnapshot }}\"\n";
    let config: Config = serde_yaml_ng::from_str(yaml).expect("template skip");
    assert!(config.install_scripts[0].skip.is_some());
}

// End-to-end offline execution

/// End-to-end execution of the generated installer, fully offline. A fake
/// release (tarball + checksums file) is served through `curl`/`uname` PATH
/// stubs so the script's real download → sha256-verify → extract → install path
/// runs under `set -eu`. Asserts the binary ends up installed.
#[cfg(unix)]
#[test]
fn installs_binary_end_to_end_offline() {
    let tmp = tempfile::tempdir().unwrap();
    let dist = tmp.path().join("dist");
    std::fs::create_dir_all(&dist).unwrap();

    run_and_read(&dist, default_cfg(), "install.sh");
    let script = dist.join("install.sh");

    let release = tmp.path().join("release");
    std::fs::create_dir_all(&release).unwrap();
    let asset = "myapp_1.2.3_linux_amd64.tar.gz";
    build_release_tarball(&release, asset, &["myapp"]);

    let sha = sha256_of(&release.join(asset));
    std::fs::write(
        release.join("myapp_1.2.3_checksums.txt"),
        format!("{sha}  {asset}\n"),
    )
    .unwrap();

    let (dest, _) = run_installer(&script, tmp.path(), &release, &[], &[]);
    assert_installed(&dest, "myapp", "fake-myapp");
}

/// Multi-binary install: an archive shipping two binaries installs both when the
/// config lists them (the correctness fix over the old singular `binary`).
#[cfg(unix)]
#[test]
fn installs_all_binaries_end_to_end() {
    let tmp = tempfile::tempdir().unwrap();
    let dist = tmp.path().join("dist");
    std::fs::create_dir_all(&dist).unwrap();

    let cfg = InstallScriptConfig {
        repo: Some("acme/tool".to_string()),
        binaries: Some(vec!["myapp".to_string(), "myapp-helper".to_string()]),
        ..Default::default()
    };
    let mut ctx = install_ctx(&dist, cfg);
    InstallScriptStage.run(&mut ctx).expect("stage run");
    let script = dist.join("install.sh");

    let release = tmp.path().join("release");
    std::fs::create_dir_all(&release).unwrap();
    let asset = "myapp_1.2.3_linux_amd64.tar.gz";
    build_release_tarball(&release, asset, &["myapp", "myapp-helper"]);

    let sha = sha256_of(&release.join(asset));
    std::fs::write(
        release.join("myapp_1.2.3_checksums.txt"),
        format!("{sha}  {asset}\n"),
    )
    .unwrap();

    let (dest, _) = run_installer(&script, tmp.path(), &release, &[], &[]);
    assert_installed(&dest, "myapp", "fake-myapp");
    assert_installed(&dest, "myapp-helper", "fake-myapp");
}

/// `verify_checksum: false` must install even when NO checksums file is
/// published — the gate is skipped, so the missing sidecar is not fatal.
#[cfg(unix)]
#[test]
fn verify_checksum_false_installs_without_checksums_file() {
    let tmp = tempfile::tempdir().unwrap();
    let dist = tmp.path().join("dist");
    std::fs::create_dir_all(&dist).unwrap();

    let cfg = InstallScriptConfig {
        repo: Some("acme/tool".to_string()),
        verify_checksum: Some(false),
        ..Default::default()
    };
    let mut ctx = install_ctx(&dist, cfg);
    InstallScriptStage.run(&mut ctx).expect("stage run");
    let script = dist.join("install.sh");

    let release = tmp.path().join("release");
    std::fs::create_dir_all(&release).unwrap();
    let asset = "myapp_1.2.3_linux_amd64.tar.gz";
    // Deliberately publish NO checksums file / sidecar.
    build_release_tarball(&release, asset, &["myapp"]);

    let (dest, _) = run_installer(&script, tmp.path(), &release, &[], &[]);
    assert_installed(&dest, "myapp", "fake-myapp");
}

/// The install dir the harness uses is a temp dir, so it is never on `$PATH`.
/// It is also writable, which is the branch that used to install in silence:
/// the hint lived inside the `$HOME/.local/bin` fallback only.
#[cfg(unix)]
#[test]
fn path_hint_fires_for_a_writable_install_dir_off_path() {
    let tmp = tempfile::tempdir().unwrap();
    let dist = tmp.path().join("dist");
    std::fs::create_dir_all(&dist).unwrap();
    run_and_read(&dist, default_cfg(), "install.sh");
    let script = dist.join("install.sh");

    let release = tmp.path().join("release");
    std::fs::create_dir_all(&release).unwrap();
    let asset = "myapp_1.2.3_linux_amd64.tar.gz";
    build_release_tarball(&release, asset, &["myapp"]);
    let sha = sha256_of(&release.join(asset));
    std::fs::write(
        release.join("myapp_1.2.3_checksums.txt"),
        format!("{sha}  {asset}\n"),
    )
    .unwrap();

    let (dest, stderr) = run_installer(&script, tmp.path(), &release, &[], &[]);
    assert_installed(&dest, "myapp", "fake-myapp");
    assert!(
        stderr.contains("is not in your PATH"),
        "a writable install dir off PATH must still warn; got:\n{stderr}"
    );
}

// Archive formats

/// Every format `crates/stage-archive` can write must have an extraction arm:
/// the archive stage's format vocabulary and the installer's are one
/// population, and a project configuring any of them ships an installer that
/// has to honour it.
///
/// The list is literal because `anodizer-stage-install-script` does not depend
/// on `anodizer-stage-archive`; a ninth family added there will NOT fail this
/// test automatically.
#[test]
fn extraction_case_covers_every_archive_stage_format() {
    let tmp = tempfile::tempdir().unwrap();
    let script = run_and_read(tmp.path(), default_cfg(), "install.sh");
    for arm in [
        "\ttar.gz | tgz)",
        "\ttar.xz | txz)",
        "\ttar.zst | tzst)",
        "\ttar)",
        "\tzip)",
        "\tgz)",
        "\txz)",
        "\tbinary)",
    ] {
        assert!(
            script.contains(arm),
            "the extraction case must carry an arm for {arm:?}:\n{script}"
        );
    }
}

/// A `tar.xz` release installs end to end: the engine bakes `FORMAT="tar.xz"`
/// into the asset arm and the script picks the matching extraction arm.
#[cfg(unix)]
#[test]
fn tar_xz_asset_extracts_end_to_end() {
    if !which("xz") {
        eprintln!("skipping tar_xz_asset_extracts_end_to_end: xz not on PATH");
        return;
    }
    single_format_install_roundtrip("tar.xz", |release, asset, binaries| {
        build_release_archive(release, asset, binaries, &["-cJf"]);
    });
}

/// A single-file `gz` asset holds the executable itself; the script
/// decompresses it under the binary's own name.
#[cfg(unix)]
#[test]
fn gz_asset_installs_the_single_file_it_holds() {
    if !which("gzip") {
        eprintln!("skipping gz_asset_installs_the_single_file_it_holds: gzip not on PATH");
        return;
    }
    single_format_install_roundtrip("gz", |release, asset, _binaries| {
        write_single_file_asset(release, asset, "gzip");
    });
}

/// The `xz` sibling of the `gz` case.
#[cfg(unix)]
#[test]
fn xz_asset_installs_the_single_file_it_holds() {
    if !which("xz") {
        eprintln!("skipping xz_asset_installs_the_single_file_it_holds: xz not on PATH");
        return;
    }
    single_format_install_roundtrip("xz", |release, asset, _binaries| {
        write_single_file_asset(release, asset, "xz");
    });
}

/// `format: binary` uploads the executable with no container and no extension
/// at all — the asset name is the rendered stem, so the script copies it into
/// place rather than trying to unpack it.
#[cfg(unix)]
#[test]
fn binary_asset_installs_the_executable_it_names() {
    single_format_install_roundtrip("binary", |release, asset, _binaries| {
        std::fs::write(release.join(asset), "#!/bin/sh\necho fake-myapp\n").unwrap();
    });
}

/// The most natural `format: binary` config names the asset after the binary
/// itself, so the downloaded file and the install target are one path. Copying
/// a file onto itself fails, and under `set -eu` that aborts the install after
/// the download and the checksum have already passed.
#[cfg(unix)]
#[test]
fn binary_asset_named_after_the_binary_installs() {
    single_format_install_roundtrip_with("binary", Some("{{ .Binary }}"), |release, asset, _| {
        std::fs::write(release.join(asset), "#!/bin/sh\necho fake-myapp\n").unwrap();
    });
}

/// A single-file format cannot say which of several binaries its one file
/// holds, so the GENERATOR refuses it while the operator can still fix the
/// config — never a `die` on a user's machine after a download.
#[test]
fn single_file_format_with_several_binaries_bails_at_render_time() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = InstallScriptConfig {
        repo: Some("acme/tool".to_string()),
        binaries: Some(vec!["myapp".to_string(), "myapp-helper".to_string()]),
        ..Default::default()
    };
    let mut ctx = install_ctx_with(tmp.path(), cfg, "v{{ Version }}", None, Some(&["gz"]));
    let err = InstallScriptStage
        .run(&mut ctx)
        .expect_err("a single-file format with several binaries must be refused")
        .to_string();
    for needle in ["myapp-helper", "gz", "myapp"] {
        assert!(
            err.contains(needle),
            "the refusal must name the binaries, the format and the crate; got {err}"
        );
    }
}

// Libc-aware asset arms

/// The gnu/musl pair for one architecture plus a platform that ships neither,
/// so both the split arms and the unsplit glob are exercised.
const DUAL_LIBC_TARGETS: &[&str] = &[
    "x86_64-unknown-linux-gnu",
    "x86_64-unknown-linux-musl",
    "aarch64-apple-darwin",
];

/// [`install_ctx`] for a release that ships both libcs on linux-amd64. The
/// name template carries the full triple: the default `{os}_{arch}` stem would
/// name both libc builds identically, which the archive stage refuses before
/// the installer is ever generated.
fn dual_libc_ctx(dist: &Path, cfg: InstallScriptConfig) -> Context {
    let mut ctx = install_ctx_with(
        dist,
        cfg,
        "v{{ Version }}",
        Some("{{ ProjectName }}_{{ Version }}_{{ Target }}"),
        None,
    );
    ctx.config.defaults.as_mut().unwrap().targets =
        Some(DUAL_LIBC_TARGETS.iter().map(|s| s.to_string()).collect());
    ctx
}

/// A single-libc release must keep the exact script it had before the arms
/// learned about libc: no probe, no suffix, byte-identical output. The golden
/// carries the rendered output captured before the split was built, and moves
/// only for a deliberate edit to the template itself.
#[test]
fn single_libc_output_byte_identical_to_previous() {
    let tmp = tempfile::tempdir().unwrap();
    let script = run_and_read(tmp.path(), default_cfg(), "install.sh");
    assert_eq!(
        script,
        include_str!("../tests/golden/install_single_libc.sh"),
        "a project with one libc per platform must see no change at all"
    );
}

/// A dual-libc release emits the probe, keys its arms by libc, and still
/// parses as POSIX `sh`.
#[test]
fn dual_libc_script_probes_the_libc_and_keys_both_arms() {
    let tmp = tempfile::tempdir().unwrap();
    let dist = tmp.path().join("dist");
    std::fs::create_dir_all(&dist).unwrap();
    let mut ctx = dual_libc_ctx(&dist, default_cfg());
    InstallScriptStage.run(&mut ctx).expect("stage run");
    let text = std::fs::read_to_string(dist.join("install.sh")).unwrap();

    assert!(
        text.contains(r#"case "${OS}-${ARCH}-${LIBC}" in"#),
        "the case subject must carry the libc segment:\n{text}"
    );
    assert!(text.contains("LIBC=gnu"), "probe missing:\n{text}");
    assert!(
        text.contains("    linux-amd64-gnu)") && text.contains("    linux-amd64-musl)"),
        "both libc arms must be present:\n{text}"
    );
    assert!(
        text.contains("    darwin-arm64-*)"),
        "an unsplit platform must still match the suffixed subject:\n{text}"
    );
    assert!(
        text.contains("Supported platforms: darwin-arm64 linux-amd64-gnu linux-amd64-musl"),
        "the --help platform list must name each libc:\n{text}"
    );
    let status = std::process::Command::new("sh")
        .arg("-n")
        .arg(dist.join("install.sh"))
        .status()
        .expect("spawn sh -n");
    assert!(status.success(), "dual-libc install.sh failed `sh -n`");
}

/// The probe must actually select the asset: a host whose `ldd` reports musl
/// installs the musl build, and one reporting glibc installs the gnu build.
/// Both branches run the real script under `sh`.
#[cfg(unix)]
#[test]
fn libc_probe_selects_the_matching_asset_on_each_host() {
    for (ldd_output, expected) in [
        ("musl libc (x86_64)\nVersion 1.2.4", "musl"),
        ("ldd (GNU libc) 2.39", "gnu"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let dist = tmp.path().join("dist");
        std::fs::create_dir_all(&dist).unwrap();
        let mut ctx = dual_libc_ctx(&dist, default_cfg());
        InstallScriptStage.run(&mut ctx).expect("stage run");
        let script = dist.join("install.sh");
        let text = std::fs::read_to_string(&script).unwrap();

        // Both assets are published, so only the probe decides which is fetched.
        let release = tmp.path().join("release");
        std::fs::create_dir_all(&release).unwrap();
        let mut checksums = String::new();
        for libc in ["gnu", "musl"] {
            let asset = arm_asset(&text, &format!("linux-amd64-{libc}"));
            // The payload names its own libc, so the installed file proves
            // which asset the probe chose.
            write_tagged_tarball(&release, &asset, &format!("fake-myapp-{libc}"));
            let sha = sha256_of(&release.join(&asset));
            checksums.push_str(&format!("{sha}  {asset}\n"));
        }
        std::fs::write(release.join("myapp_1.2.3_checksums.txt"), checksums).unwrap();

        let ldd = format!("#!/bin/sh\nprintf '%s\\n' \"{ldd_output}\"\n");
        let (dest, _) = run_installer(&script, tmp.path(), &release, &[], &[("ldd", &ldd)]);
        assert_installed(&dest, "myapp", &format!("fake-myapp-{expected}"));
    }
}

/// Render an installer for a project releasing exactly `format`, publish one
/// fixture asset built by `make_asset`, and assert the binary installs.
#[cfg(unix)]
fn single_format_install_roundtrip(format: &str, make_asset: impl Fn(&Path, &str, &[&str])) {
    single_format_install_roundtrip_with(format, None, make_asset);
}

/// [`single_format_install_roundtrip`] with an overridable archive
/// `name_template`, so a config whose asset name collides with the binary name
/// can be driven end to end.
#[cfg(unix)]
fn single_format_install_roundtrip_with(
    format: &str,
    name_template: Option<&str>,
    make_asset: impl Fn(&Path, &str, &[&str]),
) {
    let tmp = tempfile::tempdir().unwrap();
    let dist = tmp.path().join("dist");
    std::fs::create_dir_all(&dist).unwrap();
    let mut ctx = install_ctx_with(
        &dist,
        default_cfg(),
        "v{{ Version }}",
        name_template,
        Some(&[format]),
    );
    InstallScriptStage.run(&mut ctx).expect("stage run");
    let script = dist.join("install.sh");
    let text = std::fs::read_to_string(&script).unwrap();
    assert!(
        text.contains(&format!("FORMAT=\"{format}\"")),
        "the engine must bake the resolved format into the asset arm:\n{text}"
    );

    // The asset name is whatever the engine baked for linux-amd64 — the same
    // value a real release uploads.
    let asset = linux_amd64_asset(&text);
    let release = tmp.path().join("release");
    std::fs::create_dir_all(&release).unwrap();
    make_asset(&release, &asset, &["myapp"]);

    let sha = sha256_of(&release.join(&asset));
    std::fs::write(
        release.join("myapp_1.2.3_checksums.txt"),
        format!("{sha}  {asset}\n"),
    )
    .unwrap();

    let (dest, _) = run_installer(&script, tmp.path(), &release, &[], &[]);
    assert_installed(&dest, "myapp", "fake-myapp");
}

/// Read the `linux-amd64` arm's baked `ARCHIVE=` value out of a rendered script.
#[cfg(unix)]
fn linux_amd64_asset(script: &str) -> String {
    arm_asset(script, "linux-amd64")
}

/// Read `key`'s baked `ARCHIVE=` value out of a rendered script, with the
/// install-time `${version}` expansion already resolved.
#[cfg(unix)]
fn arm_asset(script: &str, key: &str) -> String {
    let arm = script
        .split(&format!("{key})"))
        .nth(1)
        .unwrap_or_else(|| panic!("a {key} arm in:\n{script}"));
    let line = arm
        .lines()
        .find(|l| l.trim_start().starts_with("ARCHIVE="))
        .expect("an ARCHIVE assignment");
    line.trim()
        .trim_start_matches("ARCHIVE=")
        .trim_matches('"')
        .replace("${version}", "1.2.3")
}

/// Build an archive named `asset` under `release` holding each named binary,
/// using the given `tar` flags.
#[cfg(unix)]
fn build_release_archive(release: &Path, asset: &str, binaries: &[&str], tar_flags: &[&str]) {
    use std::process::Command;
    let payload = release.join("payload");
    std::fs::create_dir_all(&payload).unwrap();
    for b in binaries {
        std::fs::write(payload.join(b), "#!/bin/sh\necho fake-myapp\n").unwrap();
    }
    let mut cmd = Command::new("tar");
    cmd.args(tar_flags)
        .arg(release.join(asset))
        .arg("-C")
        .arg(&payload);
    for b in binaries {
        cmd.arg(b);
    }
    assert!(
        cmd.status().expect("spawn tar").success(),
        "failed to build fixture archive"
    );
}

/// Compress a one-line executable to `release/asset` with `tool -c`.
#[cfg(unix)]
fn write_single_file_asset(release: &Path, asset: &str, tool: &str) {
    use std::process::{Command, Stdio};
    let out = std::fs::File::create(release.join(asset)).unwrap();
    let mut child = Command::new(tool)
        .arg("-c")
        .stdin(Stdio::piped())
        .stdout(out)
        .spawn()
        .expect("spawn compressor");
    use std::io::Write as _;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"#!/bin/sh\necho fake-myapp\n")
        .unwrap();
    assert!(child.wait().expect("compressor").success());
}

// Script arguments

/// `--help` describes the env vars a `curl | sh` user can never see in
/// the file's `#` comment header, and returns before any network access.
#[cfg(unix)]
#[test]
fn help_flag_prints_the_env_variables_and_exits_zero() {
    use std::process::Command;
    let tmp = tempfile::tempdir().unwrap();
    let dist = tmp.path().join("dist");
    std::fs::create_dir_all(&dist).unwrap();
    run_and_read(&dist, default_cfg(), "install.sh");
    let script = dist.join("install.sh");

    for flag in ["--help", "-h"] {
        let out = Command::new("sh")
            .arg(&script)
            .arg(flag)
            .output()
            .expect("run install.sh");
        assert!(out.status.success(), "{flag} must exit 0");
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        for needle in ["VERSION", "INSTALL_DIR", "Supported platforms", "acme/tool"] {
            assert!(
                text.contains(needle),
                "{flag} output must name {needle}; got:\n{text}"
            );
        }
    }
}

/// A mistyped flag is a typo the user must see, not an argument the installer
/// silently ignores.
#[cfg(unix)]
#[test]
fn unknown_argument_errors_with_a_help_hint() {
    use std::process::Command;
    let tmp = tempfile::tempdir().unwrap();
    let dist = tmp.path().join("dist");
    std::fs::create_dir_all(&dist).unwrap();
    run_and_read(&dist, default_cfg(), "install.sh");

    let out = Command::new("sh")
        .arg(dist.join("install.sh"))
        .arg("--bogus")
        .output()
        .expect("run install.sh");
    assert!(
        !out.status.success(),
        "an unknown argument must exit non-zero"
    );
    let text = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        text.contains("unknown argument: --bogus (try --help)"),
        "the refusal must quote the argument and point at --help; got:\n{text}"
    );
}

// E2E helpers

/// Build a gzip tarball named `asset` under `release`, containing each named
/// binary as a `#!/bin/sh` echo stub.
#[cfg(unix)]
fn write_tagged_tarball(release: &Path, asset: &str, marker: &str) {
    use std::process::Command;
    let payload = release.join(format!("payload-{marker}"));
    std::fs::create_dir_all(&payload).unwrap();
    std::fs::write(payload.join("myapp"), format!("#!/bin/sh\necho {marker}\n")).unwrap();
    let status = Command::new("tar")
        .arg("-czf")
        .arg(release.join(asset))
        .arg("-C")
        .arg(&payload)
        .arg("myapp")
        .status()
        .expect("spawn tar");
    assert!(status.success(), "failed to build fixture archive");
}

#[cfg(unix)]
fn build_release_tarball(release: &Path, asset: &str, binaries: &[&str]) {
    use std::process::Command;
    let payload = release.join("payload");
    std::fs::create_dir_all(&payload).unwrap();
    for b in binaries {
        std::fs::write(payload.join(b), "#!/bin/sh\necho fake-myapp\n").unwrap();
    }
    let mut cmd = Command::new("tar");
    cmd.args(["-czf"])
        .arg(release.join(asset))
        .arg("-C")
        .arg(&payload);
    for b in binaries {
        cmd.arg(b);
    }
    assert!(
        cmd.status().expect("spawn tar").success(),
        "failed to build fixture tarball"
    );
}

/// Run `install.sh` with `curl`/`uname` PATH stubs that serve `$FAKE_RELEASE`
/// by basename and fix the host to Linux/x86_64. Returns the install dir and
/// the script's own stderr (where every `info` line arrives).
#[cfg(unix)]
fn run_installer(
    script: &Path,
    tmp: &Path,
    release: &Path,
    extra_env: &[(&str, &str)],
    extra_stubs: &[(&str, &str)],
) -> (std::path::PathBuf, String) {
    use std::process::Command;

    let stub_dir = tmp.join("bin");
    std::fs::create_dir_all(&stub_dir).unwrap();
    write_stub(
        &stub_dir,
        "curl",
        r#"#!/bin/sh
url=""; dest=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o) dest="$2"; shift 2 ;;
    -*) shift ;;
    *) url="$1"; shift ;;
  esac
done
file="$FAKE_RELEASE/$(basename "$url")"
[ -f "$file" ] || exit 22
if [ -n "$dest" ]; then cp "$file" "$dest"; else cat "$file"; fi
"#,
    );
    write_stub(
        &stub_dir,
        "uname",
        "#!/bin/sh\ncase \"$1\" in -s) echo Linux ;; -m) echo x86_64 ;; *) echo Linux ;; esac\n",
    );

    for (name, body) in extra_stubs {
        write_stub(&stub_dir, name, body);
    }

    let dest = tmp.join("install-dest");
    std::fs::create_dir_all(&dest).unwrap();

    let real_path = std::env::var("PATH").unwrap_or_default();
    let mut cmd = Command::new("sh");
    cmd.arg(script)
        .env("VERSION", "1.2.3")
        .env("INSTALL_DIR", &dest)
        .env("FAKE_RELEASE", release)
        .env("PATH", format!("{}:{}", stub_dir.display(), real_path));
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let output = cmd.output().expect("run install.sh");
    assert!(
        output.status.success(),
        "installer exited {:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    (dest, String::from_utf8_lossy(&output.stderr).to_string())
}

/// Assert `name` was installed under `dest` and carries the expected body.
#[cfg(unix)]
fn assert_installed(dest: &Path, name: &str, needle: &str) {
    let installed = dest.join(name);
    assert!(
        installed.is_file(),
        "binary {name} was not installed to {}",
        installed.display()
    );
    let body = std::fs::read_to_string(&installed).unwrap();
    assert!(body.contains(needle), "installed the wrong file for {name}");
}

/// Write an executable `#!/bin/sh` stub named `name` into `dir`.
#[cfg(unix)]
fn write_stub(dir: &Path, name: &str, body: &str) {
    anodizer_core::test_helpers::fake_tool::write_executable_script(&dir.join(name), body);
}

/// Compute a file's sha256 via the same tools the installer uses
/// (`sha256sum`, falling back to `shasum -a 256` on macOS).
#[cfg(unix)]
fn sha256_of(path: &Path) -> String {
    use std::process::Command;
    let out = if which("sha256sum") {
        Command::new("sha256sum").arg(path).output()
    } else {
        Command::new("shasum")
            .args(["-a", "256"])
            .arg(path)
            .output()
    }
    .expect("spawn sha256 tool");
    assert!(out.status.success(), "sha256 tool failed");
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .expect("sha256 hash")
        .to_string()
}

/// A structured DATA value that literally contains a later marker's text
/// (`@NAME@` inside `base_url`) must survive the single-pass render verbatim: the
/// substituted value is never re-scanned, so it is NOT rewritten to the actual
/// `name`. Guards against the ordered-replace re-substitution bug.
#[test]
fn marker_text_in_data_value_is_not_re_substituted() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = InstallScriptConfig {
        repo: Some("acme/tool".to_string()),
        name: Some("REALNAME".to_string()),
        base_url: Some("https://example.com/@NAME@".to_string()),
        ..Default::default()
    };
    let script = run_and_read(tmp.path(), cfg, "install.sh");
    // The `@NAME@` embedded in base_url survives as literal text — it must NOT
    // be rewritten to the `name` value.
    assert!(
        script.contains(r#"BASE_URL="https://example.com/@NAME@""#),
        "literal @NAME@ inside base_url must survive verbatim, not be re-substituted:\n{script}"
    );
    assert!(
        !script.contains("https://example.com/REALNAME"),
        "base_url's @NAME@ must not be rewritten to the name value:\n{script}"
    );
}

#[cfg(unix)]
fn which(tool: &str) -> bool {
    std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("command -v {tool} >/dev/null 2>&1"))
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// An empty `release.tag` is a missing tag, not a version-infix template. The
/// installer reports it with the SAME words the release stage and binstall do,
/// so one config bug does not read as three different problems.
#[test]
fn empty_release_tag_bails_with_the_shared_message() {
    let tmp = tempfile::tempdir().unwrap();
    let mut ctx = install_ctx_with(tmp.path(), default_cfg(), "v{{ Version }}", None, None);
    ctx.config.crates[0].release = Some(anodizer_core::config::ReleaseConfig {
        tag: Some(String::new()),
        ..Default::default()
    });
    let err = InstallScriptStage
        .run(&mut ctx)
        .expect_err("an empty release.tag must bail")
        .to_string();
    assert!(
        err.contains(anodizer_core::release_tag::EMPTY_RELEASE_TAG_HELP),
        "the installer must reuse the shared empty-tag guidance verbatim: {err}"
    );
    assert!(
        !err.contains("must end with the version"),
        "an empty tag is not a version-infix template: {err}"
    );
}

/// A config with no `homepage:` writes the release owner's derived homepage
/// into the header banner: Cargo.toml `documentation` when it sets no
/// `homepage`, in single-crate, lockstep and per-crate configs.
#[test]
fn a_documentation_url_is_the_banner_homepage_in_every_config_mode() {
    use anodizer_core::test_helpers::tag_families::{
        SCOPE_MODES, scope_mode_config, scope_mode_ctx, two_family_repo,
    };
    for mode in SCOPE_MODES {
        let repo = two_family_repo();
        anodizer_core::test_helpers::cargo_fixture::write_manifest(
            &repo.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"1.0.0\"\n\
             documentation = \"https://docs.example/demo\"\n\
             repository = \"https://code.example/demo\"\n",
        );
        let mut config = scope_mode_config(mode, |c| {
            c.builds = Some(vec![BuildConfig {
                id: Some("demo".to_string()),
                binary: Some("demo".to_string()),
                ..Default::default()
            }]);
            c.archives = ArchivesConfig::Configs(vec![ArchiveConfig {
                formats: Some(vec!["tar.gz".to_string()]),
                ..Default::default()
            }]);
        });
        config.dist = repo.path().join("dist");
        std::fs::create_dir_all(&config.dist).unwrap();
        config.install_scripts = vec![default_cfg()];
        config.defaults = Some(Defaults {
            targets: Some(vec!["x86_64-unknown-linux-gnu".to_string()]),
            ..Default::default()
        });
        config.populate_derived_metadata(repo.path());
        let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
        ctx.set_env_source(anodizer_core::MapEnvSource::new());
        InstallScriptStage
            .run(&mut ctx)
            .unwrap_or_else(|e| panic!("{mode}: {e:#}"));
        let script = std::fs::read_to_string(repo.path().join("dist/install.sh"))
            .unwrap_or_else(|e| panic!("{mode}: {e}"));
        assert!(
            script.lines().any(|l| l == "# https://docs.example/demo"),
            "{mode}:\n{script}"
        );
    }
}
