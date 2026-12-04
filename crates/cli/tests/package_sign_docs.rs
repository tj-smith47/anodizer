//! The lines the nfpm page quotes for the signature inside a package in a
//! build-then-publish release are what the package-sign stage prints.
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

use std::path::Path;
use std::process::Command;

use anodizer_core::artifact::{Artifact, ArtifactKind};
use anodizer_core::config::CrateConfig;
use anodizer_core::log::LogCapture;
use anodizer_core::stage::Stage as _;
use anodizer_core::test_helpers::TestContextBuilder;
use anodizer_core::test_helpers::docs_pages::read_docs_page;
use anodizer_core::test_helpers::package_signing::{package_fixture as fixture, tools_present};
use anodizer_stage_nfpm::PackageSignStage;

const PAGE: &str = "packages/nfpm.md";

/// The key id the page prints for the release key; the key the test makes
/// is read as this one.
const PAGE_KEY: &str = "F4E532E63F185460";

/// The page's packages: file name, packager format, fixture extension.
const PACKAGES: [(&str, &str, &str); 3] = [
    ("myapp_1.2.0_amd64.deb", "deb", "deb"),
    ("myapp-1.2.0-1.x86_64.rpm", "rpm", "rpm"),
    ("myapp_1.2.0_x86_64.apk", "apk", "apk"),
];

/// The page's `signature:` blocks, with the two key paths filled in.
fn page_crate(gpg_key: &str, apk_key: &str) -> CrateConfig {
    serde_yaml_ng::from_str(&format!(
        r#"
name: myapp
path: .
tag_template: "v{{{{ .Version }}}}"
nfpms:
  - id: pkgs
    formats: [deb, rpm, apk]
    deb: {{ signature: {{ key_file: "{gpg_key}" }} }}
    rpm: {{ signature: {{ key_file: "{gpg_key}" }} }}
    apk: {{ signature: {{ key_file: "{apk_key}", key_name: releases@example.com }} }}
"#
    ))
    .expect("the page's crate")
}

fn add(
    ctx: &mut anodizer_core::context::Context,
    dist: &Path,
    name: &str,
    format: &str,
    id: &str,
    bytes: &[u8],
) {
    let path = dist.join(name);
    std::fs::write(&path, bytes).unwrap();
    ctx.artifacts.add(Artifact {
        kind: if format == "msix" {
            ArtifactKind::Installer
        } else {
            ArtifactKind::LinuxPackage
        },
        name: String::new(),
        path,
        target: None,
        crate_name: "myapp".to_string(),
        metadata: [("format", format), ("id", id)]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        size: None,
    });
}

/// Run the stage over `dist` holding the page's three packages as the
/// `<stem>.*` fixtures; the lines it printed, or its error.
fn run_over(dist: &Path, builder: TestContextBuilder, stem: &str) -> Result<Vec<String>, String> {
    run_at(dist, builder, stem, anodizer_core::log::LogLevel::Status)
}

/// As [`run_over`], keeping the lines printed at `level`.
fn run_at(
    dist: &Path,
    builder: TestContextBuilder,
    stem: &str,
    level: anodizer_core::log::LogLevel,
) -> Result<Vec<String>, String> {
    let mut ctx = builder.tag("v1.2.0").dist(dist.to_path_buf()).build();
    let capture = LogCapture::new();
    ctx.with_log_capture(capture.clone());
    // The host's own key variables are not the test's.
    for var in ["GPG_KEY_PATH", "APK_PRIVATE_KEY_PATH"] {
        ctx.template_vars_mut().set_env(var, "");
    }
    for (name, format, ext) in PACKAGES {
        if !dist.join(name).exists() {
            std::fs::write(dist.join(name), fixture(&format!("{stem}.{ext}"))).unwrap();
        }
        let bytes = std::fs::read(dist.join(name)).unwrap();
        add(&mut ctx, dist, name, format, "pkgs", &bytes);
    }
    PackageSignStage
        .run(&mut ctx)
        .map(|()| {
            capture
                .all_messages()
                .into_iter()
                .filter(|(printed, _)| *printed == level)
                .map(|(_, m)| m)
                .collect()
        })
        .map_err(|e| format!("{e:#}"))
}

/// The page's lines that `keep` selects, in page order.
fn quoted(keep: impl Fn(&str) -> bool) -> Vec<String> {
    read_docs_page(PAGE)
        .lines()
        .filter(|line| keep(line))
        .map(str::to_string)
        .collect()
}

#[test]
fn the_lines_a_run_without_a_key_prints_are_the_ones_the_nfpm_page_quotes() {
    let builder = || {
        TestContextBuilder::new().crates(vec![page_crate(
            "{{ .Env.GPG_KEY_PATH }}",
            "{{ .Env.APK_PRIVATE_KEY_PATH }}",
        )])
    };

    let dist = tempfile::tempdir().unwrap();
    let stripped = run_over(
        dist.path(),
        builder().skip_stages(vec!["sign".to_string()]),
        "signed2",
    )
    .unwrap();
    assert_eq!(
        quoted(|l| l.starts_with("stripped the embedded signature of ")),
        stripped,
        "the --skip=sign lines"
    );

    let dist = tempfile::tempdir().unwrap();
    let err = run_over(dist.path(), builder(), "signed2").unwrap_err();
    assert_eq!(
        quoted(|l| l.starts_with("package-sign: nfpms[0].deb")),
        [err],
        "the missing-key error"
    );

    // A dry run names the same stop for each package and counts none.
    let dist = tempfile::tempdir().unwrap();
    let warned = run_at(
        dist.path(),
        builder().dry_run(true),
        "signed2",
        anodizer_core::log::LogLevel::Warn,
    )
    .unwrap();
    assert_eq!(warned.len(), PACKAGES.len(), "one warning per package");
    assert_eq!(
        quoted(|l| l.starts_with("a real run fails here: ")),
        warned[..1],
        "the dry-run warning for the deb"
    );
    let counted = run_over(dist.path(), builder().dry_run(true), "signed2").unwrap();
    assert!(
        counted.iter().all(|l| !l.starts_with("(dry-run) would ")),
        "a dry run that stops at every package counts none: {counted:?}"
    );

    let dist = tempfile::tempdir().unwrap();
    let skipped = run_over(
        dist.path(),
        builder().publisher_allowlist(vec!["npm".into(), "pypi".into(), "cargo".into()]),
        "signed2",
    )
    .unwrap();
    assert_eq!(
        quoted(|l| l.starts_with("skipped package-sign")),
        skipped,
        "the line of a run that uploads no package"
    );
    assert_eq!(skipped, [anodizer_stage_nfpm::SKIPPED_NO_CONSUMER]);
    assert_eq!(
        quoted(|l| l.starts_with("left ") && l.contains(" out of the attestation subjects")),
        [anodizer_stage_attest::packages_left_out_line(
            PACKAGES.len()
        )],
        "the attestation line of the same run"
    );

    // The page's msix entry is the crate's only one, and its certificate
    // path is set while the msix was built without it.
    let msix_crate: CrateConfig = serde_yaml_ng::from_str(
        r#"
name: myapp
path: .
tag_template: "v{{ .Version }}"
nfpms:
  - id: win
    formats: [msix]
    msix:
      publisher: "CN=My Company, O=My Company, C=US"
      signature:
        pfx_file: "{{ .Env.MSIX_PFX_PATH }}"
"#,
    )
    .expect("the page's msix crate");
    let dist = tempfile::tempdir().unwrap();
    let mut ctx = TestContextBuilder::new()
        .crates(vec![msix_crate])
        .tag("v1.2.0")
        .dist(dist.path().to_path_buf())
        .build();
    ctx.template_vars_mut()
        .set_env("MSIX_PFX_PATH", "/certs/release.pfx");
    add(
        &mut ctx,
        dist.path(),
        "myapp_1.2.0.0_x64.msix",
        "msix",
        "win",
        b"PK\x03\x04 AppxManifest.xml",
    );
    let err = format!("{:#}", PackageSignStage.run(&mut ctx).unwrap_err());
    assert_eq!(
        quoted(|l| l.starts_with("package-sign: myapp_1.2.0.0_x64.msix")),
        [err],
        "the msix refusal"
    );
}

/// The re-signed lines and, over the same dist, the lines of the second
/// run. The gpg key is made for the test, so its id is read as the page's.
#[test]
fn the_lines_a_run_with_the_release_key_prints_are_the_ones_the_nfpm_page_quotes() {
    if !tools_present(&["gpg", "openssl"]) {
        return;
    }
    let keys = tempfile::Builder::new().prefix("psd").tempdir().unwrap();
    let home = keys.path().join("home");
    std::fs::create_dir(&home).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        // exec-writer-ok: a GnuPG home directory, never run
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let gpg = |args: &[&str]| -> Vec<u8> {
        let output = Command::new("gpg")
            .arg("--homedir")
            .arg(&home)
            .args([
                "--batch",
                "--no-tty",
                "--pinentry-mode",
                "loopback",
                "--passphrase",
                "",
            ])
            .args(args)
            .output()
            .expect("gpg");
        assert!(
            output.status.success(),
            "gpg {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };
    gpg(&[
        "--quick-gen-key",
        "releases@example.com",
        "rsa2048",
        "sign",
        "never",
    ]);
    let listing = String::from_utf8(gpg(&["--with-colons", "--list-secret-keys"])).unwrap();
    let key_id = listing
        .lines()
        .find(|l| l.starts_with("sec:"))
        .and_then(|l| l.split(':').nth(4))
        .expect("the key id")
        .to_string();
    let secret = keys.path().join("secret.asc");
    std::fs::write(&secret, gpg(&["--armor", "--export-secret-keys"])).unwrap();
    let _ = Command::new("gpgconf")
        .arg("--homedir")
        .arg(&home)
        .args(["--kill", "all"])
        .output();
    let apk = keys.path().join("apk.pem");
    let made = Command::new("openssl")
        .arg("genrsa")
        .arg("-out")
        .arg(&apk)
        .arg("2048")
        .output()
        .expect("openssl");
    assert!(made.status.success());

    let builder = || {
        TestContextBuilder::new().crates(vec![page_crate(
            &secret.display().to_string(),
            &apk.display().to_string(),
        )])
    };
    let as_the_page = |lines: Vec<String>| -> Vec<String> {
        lines.iter().map(|l| l.replace(&key_id, PAGE_KEY)).collect()
    };
    let dist = tempfile::tempdir().unwrap();
    let dry = run_over(dist.path(), builder().dry_run(true), "signed2").unwrap();
    assert_eq!(
        quoted(|l| l.starts_with("(dry-run) would ")),
        dry,
        "the dry-run line"
    );
    let first = as_the_page(run_over(dist.path(), builder(), "signed2").unwrap());
    assert_eq!(
        quoted(|l| l.starts_with("re-signed ")),
        first,
        "the first run"
    );
    let second = as_the_page(run_over(dist.path(), builder(), "signed2").unwrap());
    assert_eq!(
        quoted(|l| l.contains(" already carries key ") && !l.starts_with('|')),
        second,
        "the second run over the same dist"
    );
}
