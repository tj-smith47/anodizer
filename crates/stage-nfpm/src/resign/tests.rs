//! Tests of the package-sign stage over the packages under
//! `crates/core/src/package_signature/fixtures/` (nfpm 2.46.3 builds:
//! `unsigned.*`, `signed.*` by an RSA key, `signed2.*` by an Ed25519 key),
//! with keys made inside each test by the real `gpg` and `openssl`.

use std::path::{Path, PathBuf};
use std::process::Command;

use anodizer_core::artifact::{Artifact, ArtifactKind};
use anodizer_core::config::{Config, CrateConfig, NfpmConfig};
use anodizer_core::context::{Context, ContextOptions};
use anodizer_core::log::LogCapture;
use anodizer_core::package_signature::{self as sig, EmbeddedSignature, Messages, PackageFormat};
use anodizer_core::test_helpers::TestContextBuilder;

use super::*;

/// The key id of the RSA key `signed.deb` and `signed.rpm` carry.
const FIXTURE_KEY_ID: &str = "756E1671132663A9";

/// Whether every tool in `tools` runs. A missing tool skips the test with a
/// message, and fails it under `CI`.
fn tools_present(tools: &[&str]) -> bool {
    for tool in tools {
        let runs = Command::new(tool)
            .arg(if *tool == "openssl" {
                "version"
            } else {
                "--version"
            })
            .output()
            .is_ok_and(|o| o.status.success());
        if !runs {
            assert!(
                !anodizer_core::env_source::runs_under_ci(),
                "{tool} is required under CI"
            );
            eprintln!("skipped: {tool} is not installed");
            return false;
        }
    }
    true
}

fn run_ok(cmd: &mut Command) -> Vec<u8> {
    let output = cmd.output().expect("spawn");
    assert!(
        output.status.success(),
        "{cmd:?} failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

/// A gpg key made in a home of its own, exported to `secret.asc` and
/// `public.asc`.
struct GpgTestKey {
    dir: tempfile::TempDir,
    key_id: String,
}

impl GpgTestKey {
    fn new(email: &str, passphrase: &str) -> Self {
        let dir = tempfile::Builder::new().prefix("psk").tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir(&home).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // exec-writer-ok: a GnuPG home directory, never run
            std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let gpg = |args: &[&str]| {
            let mut cmd = Command::new("gpg");
            cmd.arg("--homedir").arg(&home).args([
                "--batch",
                "--no-tty",
                "--pinentry-mode",
                "loopback",
                "--passphrase",
                passphrase,
            ]);
            cmd.args(args);
            run_ok(&mut cmd)
        };
        gpg(&["--quick-gen-key", email, "rsa2048", "sign", "never"]);
        let listing = String::from_utf8(gpg(&["--with-colons", "--list-secret-keys"])).unwrap();
        let key_id = gpg::parse_secret_keys(&listing).key_ids[0].clone();
        std::fs::write(
            dir.path().join("secret.asc"),
            gpg(&["--armor", "--export-secret-keys"]),
        )
        .unwrap();
        std::fs::write(dir.path().join("public.asc"), gpg(&["--armor", "--export"])).unwrap();
        Self { dir, key_id }
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    fn secret(&self) -> String {
        self.dir.path().join("secret.asc").display().to_string()
    }

    fn public(&self) -> PathBuf {
        self.dir.path().join("public.asc")
    }

    /// Whether the real gpg, holding only this key, accepts `signature`
    /// over `message`.
    fn gpg_verifies(&self, message: &[u8], signature: &[u8]) -> bool {
        let message_path = self.dir.path().join("m.bin");
        let signature_path = self.dir.path().join("s.bin");
        std::fs::write(&message_path, message).unwrap();
        std::fs::write(&signature_path, signature).unwrap();
        Command::new("gpg")
            .arg("--homedir")
            .arg(self.home())
            .args(["--batch", "--no-tty", "--verify"])
            .arg(&signature_path)
            .arg(&message_path)
            .output()
            .unwrap()
            .status
            .success()
    }

    /// Whether `rpm -K`, with this key imported into a database of its own,
    /// reports the package's signatures good. `None` when `rpm` is absent.
    fn rpm_checks(&self, package: &Path) -> Option<String> {
        Command::new("rpm").arg("--version").output().ok()?;
        let db = self.dir.path().join("rpmdb");
        std::fs::create_dir_all(&db).unwrap();
        run_ok(
            Command::new("rpm")
                .arg("--dbpath")
                .arg(&db)
                .arg("--import")
                .arg(self.public()),
        );
        let output = Command::new("rpm")
            .arg("--dbpath")
            .arg(&db)
            .arg("-K")
            .arg(package)
            .output()
            .unwrap();
        Some(format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ))
    }
}

impl Drop for GpgTestKey {
    fn drop(&mut self) {
        let _ = Command::new("gpgconf")
            .arg("--homedir")
            .arg(self.home())
            .args(["--kill", "gpg-agent"])
            .output();
    }
}

/// An RSA key openssl made, with its public half beside it.
struct ApkTestKey {
    dir: tempfile::TempDir,
}

impl ApkTestKey {
    fn new(passphrase: Option<&str>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let private = dir.path().join("apk.pem");
        let mut cmd = Command::new("openssl");
        cmd.arg("genrsa").arg("-out").arg(&private);
        if let Some(passphrase) = passphrase {
            cmd.args(["-aes256", "-passout", &format!("pass:{passphrase}")]);
        }
        cmd.arg("2048");
        run_ok(&mut cmd);
        let mut cmd = Command::new("openssl");
        cmd.arg("pkey").arg("-in").arg(&private);
        cmd.args(["-passin", &format!("pass:{}", passphrase.unwrap_or(""))]);
        cmd.arg("-pubout")
            .arg("-out")
            .arg(dir.path().join("apk.pub"));
        run_ok(&mut cmd);
        Self { dir }
    }

    fn private(&self) -> String {
        self.dir.path().join("apk.pem").display().to_string()
    }

    /// Whether the real openssl accepts the apk's signature over its
    /// control member with the public key.
    fn openssl_verifies(&self, apk: &[u8]) -> bool {
        let Some(EmbeddedSignature::Apk { signature, .. }) =
            sig::read(PackageFormat::Apk, apk).unwrap()
        else {
            return false;
        };
        let Messages::Apk(control) = sig::messages(PackageFormat::Apk, apk).unwrap() else {
            return false;
        };
        let control_path = self.dir.path().join("control");
        let signature_path = self.dir.path().join("signature");
        std::fs::write(&control_path, control).unwrap();
        std::fs::write(&signature_path, signature).unwrap();
        Command::new("openssl")
            .args(["dgst", "-sha1", "-verify"])
            .arg(self.dir.path().join("apk.pub"))
            .arg("-signature")
            .arg(&signature_path)
            .arg(&control_path)
            .output()
            .unwrap()
            .status
            .success()
    }
}

fn fixture(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../core/src/package_signature/fixtures")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn nfpms(yaml: &str) -> Vec<NfpmConfig> {
    serde_yaml_ng::from_str(yaml).expect("nfpms yaml")
}

fn app_crate(nfpms_yaml: &str) -> CrateConfig {
    CrateConfig {
        name: "app".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        nfpms: Some(nfpms(nfpms_yaml)),
        ..Default::default()
    }
}

/// A dist holding fixtures, and the context of a publish run over it.
struct Fixture {
    dist: tempfile::TempDir,
    ctx: Context,
    capture: LogCapture,
}

impl Fixture {
    fn new(builder: TestContextBuilder) -> Self {
        let dist = tempfile::tempdir().unwrap();
        Self::over(dist, builder)
    }

    fn over(dist: tempfile::TempDir, builder: TestContextBuilder) -> Self {
        let mut ctx = builder
            .tag("v1.0.0")
            .verbose(true)
            .dist(dist.path().to_path_buf())
            .build();
        let capture = LogCapture::new();
        ctx.with_log_capture(capture.clone());
        Self { dist, ctx, capture }
    }

    /// Copy the fixture `source` into the dist as `name` and register it as
    /// a package of `crate_name` built by the nfpm entry `id`.
    fn add(&mut self, source: &str, name: &str, format: &str, crate_name: &str, id: Option<&str>) {
        let path = self.dist.path().join("linux").join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, fixture(source)).unwrap();
        let mut metadata = std::collections::HashMap::from([
            ("format".to_string(), format.to_string()),
            ("sha256".to_string(), "stale".to_string()),
        ]);
        if let Some(id) = id {
            metadata.insert("id".to_string(), id.to_string());
        }
        self.ctx.artifacts.add(Artifact {
            kind: match format {
                "src.rpm" => ArtifactKind::SourceRpm,
                "msix" => ArtifactKind::Installer,
                _ => ArtifactKind::LinuxPackage,
            },
            name: String::new(),
            path,
            target: None,
            crate_name: crate_name.to_string(),
            metadata,
            size: None,
        });
    }

    /// The three `<stem>.*` fixtures as packages of `app`'s entry `pkgs`.
    fn add_all(&mut self, stem: &str) {
        for ext in ["deb", "rpm", "apk"] {
            self.add(
                &format!("{stem}.{ext}"),
                &format!("app.{ext}"),
                ext,
                "app",
                Some("pkgs"),
            );
        }
    }

    /// Start a new capture, dropping the lines logged so far.
    fn recapture(&mut self) {
        self.capture = LogCapture::new();
        self.ctx.with_log_capture(self.capture.clone());
    }

    fn bytes(&self, name: &str) -> Vec<u8> {
        std::fs::read(self.path(name)).unwrap()
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dist.path().join("linux").join(name)
    }

    fn run(&mut self) -> Result<()> {
        run_with(&mut self.ctx, &Tools::default())
    }

    fn lines(&self) -> Vec<String> {
        self.capture
            .all_messages()
            .into_iter()
            .map(|(_, m)| m)
            .collect()
    }

    fn artifact(&self, name: &str) -> &Artifact {
        self.ctx
            .artifacts
            .all()
            .iter()
            .find(|a| a.name() == name)
            .unwrap()
    }

    fn record(&self) -> serde_json::Value {
        serde_json::from_str(
            &std::fs::read_to_string(EmbeddedSignatureRecord::path(self.dist.path())).unwrap(),
        )
        .unwrap()
    }
}

/// One entry `pkgs` that signs a deb and rpm with `gpg_key` and an apk with
/// `apk_key`.
fn signing_config(gpg_key: &str, apk_key: &str) -> String {
    format!(
        r#"
- id: pkgs
  formats: [deb, rpm, apk]
  deb: {{ signature: {{ key_file: "{gpg_key}" }} }}
  rpm: {{ signature: {{ key_file: "{gpg_key}" }} }}
  apk: {{ signature: {{ key_file: "{apk_key}", key_name: release }} }}
"#
    )
}

fn issuer(format: PackageFormat, bytes: &[u8]) -> Vec<String> {
    sig::read(format, bytes)
        .unwrap()
        .map(|s| s.issuer_key_ids())
        .unwrap_or_default()
}

/// Whether the real gpg accepts every signature of a deb or rpm.
fn gpg_accepts(key: &GpgTestKey, format: PackageFormat, bytes: &[u8]) -> bool {
    let messages = sig::messages(format, bytes).unwrap();
    let Some(signature) = sig::read(format, bytes).unwrap() else {
        return false;
    };
    let pairs = signed_pairs(&messages, &signature);
    !pairs.is_empty() && pairs.iter().all(|(m, s)| key.gpg_verifies(m, s))
}

#[test]
fn the_secret_key_listing_gives_every_key_id_and_the_newest_creation_time() {
    let listing = "sec:u:2048:1:AAAAAAAAAAAAAAAA:1600000000:::u:::scESC:::+:::23::0:\n\
                   fpr:::::::::0000000000000000000000000000000000000000:\n\
                   uid:u::::1600000000::X::release::::::::::0:\n\
                   ssb:u:2048:1:bbbbbbbbbbbbbbbb:1700000000::::::s:::+:::23:\n";
    assert_eq!(
        gpg::parse_secret_keys(listing),
        gpg::SecretKeys {
            key_ids: vec![
                "AAAAAAAAAAAAAAAA".to_string(),
                "BBBBBBBBBBBBBBBB".to_string()
            ],
            primaries: 1,
            newest_creation: 1_700_000_000,
        }
    );
}

#[test]
fn a_resigned_deb_rpm_and_apk_verify_with_the_new_key_and_keep_every_other_byte() {
    if !tools_present(&["gpg", "openssl"]) {
        return;
    }
    let gpg_key = GpgTestKey::new("release@example.com", "");
    let apk_key = ApkTestKey::new(None);
    let mut f = Fixture::new(
        TestContextBuilder::new().crates(vec![app_crate(&signing_config(
            &gpg_key.secret(),
            &apk_key.private(),
        ))]),
    );
    f.add_all("signed");
    f.run().unwrap();

    for (ext, format) in [("deb", PackageFormat::Deb), ("rpm", PackageFormat::Rpm)] {
        let name = format!("app.{ext}");
        let bytes = f.bytes(&name);
        assert_eq!(
            issuer(format, &bytes),
            std::slice::from_ref(&gpg_key.key_id),
            "{name}"
        );
        assert!(gpg_accepts(&gpg_key, format, &bytes), "{name}");
        assert_eq!(
            sig::unsigned_sha256(format, &bytes).unwrap(),
            sig::unsigned_sha256(format, &fixture(&format!("signed.{ext}"))).unwrap(),
            "{name} changed outside its signature"
        );
        assert!(
            f.lines().contains(&format!(
                "re-signed {name} ({ext}, key {}; was {FIXTURE_KEY_ID})",
                gpg_key.key_id
            )),
            "{:?}",
            f.lines()
        );
        let artifact = f.artifact(&name);
        assert_eq!(
            artifact.metadata.get(EMBEDDED_SIGNATURE_KEY_META),
            Some(&gpg_key.key_id)
        );
        assert!(!artifact.metadata.contains_key("sha256"), "{name}");
    }
    // The deb keeps its three members and gains nothing but the signature.
    let deb = f.bytes("app.deb");
    let signed = fixture("signed.deb");
    let cut = signed.windows(4).position(|w| w == b"_gpg").unwrap();
    assert_eq!(deb[..cut], signed[..cut]);
    if let Some(report) = gpg_key.rpm_checks(&f.path("app.rpm")) {
        assert!(report.contains("signatures OK"), "rpm -K: {report}");
    }

    let apk = f.bytes("app.apk");
    assert!(apk_key.openssl_verifies(&apk));
    assert_eq!(
        sig::unsigned_sha256(PackageFormat::Apk, &apk).unwrap(),
        sig::unsigned_sha256(PackageFormat::Apk, &fixture("signed.apk")).unwrap()
    );
    assert!(
        f.lines().contains(
            &"re-signed app.apk (apk, key release.rsa.pub; was fixture.rsa.pub)".to_string()
        ),
        "{:?}",
        f.lines()
    );
    assert_eq!(
        f.artifact("app.apk")
            .metadata
            .get(EMBEDDED_SIGNATURE_KEY_META),
        Some(&"release.rsa.pub".to_string())
    );
}

#[test]
fn an_unsigned_package_gains_the_signature_the_config_names() {
    if !tools_present(&["gpg", "openssl"]) {
        return;
    }
    let gpg_key = GpgTestKey::new("release@example.com", "");
    let apk_key = ApkTestKey::new(None);
    let config = format!(
        r#"
- id: pkgs
  formats: [deb, rpm, apk]
  deb: {{ signature: {{ key_file: "{gpg}", type: maint }} }}
  rpm: {{ signature: {{ key_file: "{gpg}" }} }}
  apk: {{ signature: {{ key_file: "{apk}" }} }}
"#,
        gpg = gpg_key.secret(),
        apk = apk_key.private()
    );
    let mut f = Fixture::new(TestContextBuilder::new().crates(vec![app_crate(&config)]));
    f.add_all("unsigned");
    f.run().unwrap();

    let deb = f.bytes("app.deb");
    let Some(EmbeddedSignature::Deb { member, .. }) = sig::read(PackageFormat::Deb, &deb).unwrap()
    else {
        panic!("the deb gained no signature");
    };
    assert_eq!(member, "_gpgmaint");
    assert!(gpg_accepts(&gpg_key, PackageFormat::Deb, &deb));
    assert_eq!(
        sig::strip(PackageFormat::Deb, &deb).unwrap(),
        fixture("unsigned.deb")
    );

    let rpm = f.bytes("app.rpm");
    let Some(EmbeddedSignature::Rpm {
        header: Some(header),
        header_and_payload: Some(payload),
    }) = sig::read(PackageFormat::Rpm, &rpm).unwrap()
    else {
        panic!("the rpm gained no signature pair");
    };
    assert_eq!((header.tag, payload.tag), (268, 1002));
    assert!(gpg_accepts(&gpg_key, PackageFormat::Rpm, &rpm));
    if let Some(report) = gpg_key.rpm_checks(&f.path("app.rpm")) {
        assert!(report.contains("signatures OK"), "rpm -K: {report}");
    }

    // The apk's key name comes from the maintainer its `.PKGINFO` names.
    let apk = f.bytes("app.apk");
    let maintainer = sig::apk_maintainer_address(&apk).unwrap().unwrap();
    assert_eq!(
        sig::read(PackageFormat::Apk, &apk)
            .unwrap()
            .unwrap()
            .apk_key_name(),
        Some(format!("{maintainer}.rsa.pub").as_str())
    );
    assert!(apk_key.openssl_verifies(&apk));
    assert!(
        f.lines()
            .contains(&format!("signed app.deb (deb, key {})", gpg_key.key_id)),
        "{:?}",
        f.lines()
    );
}

#[test]
fn skip_sign_strips_the_embedded_signature_and_needs_no_key() {
    let word = "sign";
    let mut f = Fixture::new(
        TestContextBuilder::new()
            .crates(vec![app_crate(&signing_config(
                "{{ .Env.NO_SUCH_KEY }}",
                "{{ .Env.NO_SUCH_KEY }}",
            ))])
            .skip_stages(vec![word.to_string()]),
    );
    f.add_all("signed");
    f.run().unwrap();
    for (ext, format) in [
        ("deb", PackageFormat::Deb),
        ("rpm", PackageFormat::Rpm),
        ("apk", PackageFormat::Apk),
    ] {
        let name = format!("app.{ext}");
        assert_eq!(
            f.bytes(&name),
            fixture(&format!("unsigned.{ext}")),
            "{name} under --skip={word}"
        );
        assert!(
            f.lines().contains(&format!(
                "stripped the embedded signature of {name} (--skip={word})"
            )),
            "{:?}",
            f.lines()
        );
        let artifact = f.artifact(&name);
        assert!(!artifact.metadata.contains_key("sha256"));
        assert!(!artifact.metadata.contains_key(EMBEDDED_SIGNATURE_KEY_META));
        assert_eq!(sig::read(format, &f.bytes(&name)).unwrap(), None);
    }
    assert_eq!(f.record()["packages"][0]["action"], "stripped");
    assert!(f.record()["packages"][0].get("key").is_none());
}

#[test]
fn a_package_already_signed_by_the_key_is_left_untouched_and_says_so() {
    if !tools_present(&["gpg", "openssl"]) {
        return;
    }
    let gpg_key = GpgTestKey::new("release@example.com", "");
    let apk_key = ApkTestKey::new(None);
    let crates = vec![app_crate(&signing_config(
        &gpg_key.secret(),
        &apk_key.private(),
    ))];
    let mut f = Fixture::new(TestContextBuilder::new().crates(crates));
    f.add_all("signed");
    f.run().unwrap();
    let first: Vec<Vec<u8>> = ["app.deb", "app.rpm", "app.apk"]
        .iter()
        .map(|n| f.bytes(n))
        .collect();
    let record = f.record();
    let modified = std::fs::metadata(f.path("app.deb"))
        .unwrap()
        .modified()
        .unwrap();
    f.recapture();

    f.run().unwrap();
    let second: Vec<Vec<u8>> = ["app.deb", "app.rpm", "app.apk"]
        .iter()
        .map(|n| f.bytes(n))
        .collect();
    assert!(first == second, "a second run changed a package");
    assert_eq!(
        std::fs::metadata(f.path("app.deb"))
            .unwrap()
            .modified()
            .unwrap(),
        modified,
        "the deb was written again"
    );
    assert_eq!(f.record(), record);
    for line in [
        format!("app.deb already carries key {}", gpg_key.key_id),
        format!("app.rpm already carries key {}", gpg_key.key_id),
        "app.apk already carries key release.rsa.pub".to_string(),
    ] {
        assert!(f.lines().contains(&line), "{line}: {:?}", f.lines());
    }
    assert!(!f.lines().iter().any(|l| l.contains("re-signed")));
}

#[test]
fn resigning_twice_from_the_same_input_gives_the_same_bytes() {
    if !tools_present(&["gpg", "openssl"]) {
        return;
    }
    let gpg_key = GpgTestKey::new("release@example.com", "");
    let apk_key = ApkTestKey::new(None);
    let mut runs = Vec::new();
    for _ in 0..2 {
        let mut f = Fixture::new(TestContextBuilder::new().crates(vec![app_crate(
            &signing_config(&gpg_key.secret(), &apk_key.private()),
        )]));
        f.add_all("signed");
        f.run().unwrap();
        runs.push(
            ["app.deb", "app.rpm", "app.apk"]
                .iter()
                .map(|n| f.bytes(n))
                .collect::<Vec<_>>(),
        );
        // A signature made a second later would differ were its time the
        // clock's.
        std::thread::sleep(std::time::Duration::from_millis(1100));
    }
    assert!(
        runs[0] == runs[1],
        "two runs over one dist wrote different packages"
    );
}

#[test]
fn a_passphrase_protected_key_signs_with_the_ladder_passphrase_and_no_line_shows_it() {
    if !tools_present(&["gpg", "openssl"]) {
        return;
    }
    let passphrase = "correct-horse-battery-staple";
    let gpg_key = GpgTestKey::new("release@example.com", passphrase);
    let apk_key = ApkTestKey::new(Some(passphrase));
    let crates = || {
        vec![app_crate(&signing_config(
            &gpg_key.secret(),
            &apk_key.private(),
        ))]
    };

    let mut f = Fixture::new(TestContextBuilder::new().crates(crates()));
    f.ctx
        .template_vars_mut()
        .set_env("NFPM_PKGS_PASSPHRASE", passphrase);
    f.add_all("signed");
    f.run().unwrap();
    assert!(gpg_accepts(
        &gpg_key,
        PackageFormat::Deb,
        &f.bytes("app.deb")
    ));
    assert!(gpg_accepts(
        &gpg_key,
        PackageFormat::Rpm,
        &f.bytes("app.rpm")
    ));
    assert!(apk_key.openssl_verifies(&f.bytes("app.apk")));
    let lines = f.lines();
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("running gpg ") && l.contains("--detach-sign")),
        "{lines:?}"
    );
    assert!(
        lines.iter().any(|l| l.starts_with("running openssl dgst")
            && l.contains("-passin env:ANODIZER_APK_KEY_PASSPHRASE")),
        "{lines:?}"
    );
    assert!(
        !lines.iter().any(|l| l.contains(passphrase)),
        "a line shows the passphrase: {lines:?}"
    );

    // With no passphrase anywhere the error names the variables read.
    let mut f = Fixture::new(TestContextBuilder::new().sealed_env().crates(crates()));
    f.add("signed.deb", "app.deb", "deb", "app", Some("pkgs"));
    let err = format!("{:#}", f.run().unwrap_err());
    assert!(
        err.starts_with(
            "package-sign: gpg could not sign app.deb with nfpms[0].deb.signature.key_file \
             (crate 'app'): the key is passphrase-protected and none of \
             NFPM_PKGS_deb_PASSPHRASE, NFPM_PKGS_PASSPHRASE, NFPM_PASSPHRASE is set"
        ),
        "{err}"
    );
    assert_eq!(f.bytes("app.deb"), fixture("signed.deb"));

    let mut f = Fixture::new(TestContextBuilder::new().sealed_env().crates(crates()));
    f.add("signed.apk", "app.apk", "apk", "app", Some("pkgs"));
    let err = format!("{:#}", f.run().unwrap_err());
    assert!(
        err.starts_with(
            "package-sign: openssl could not read nfpms[0].apk.signature.key_file (crate 'app') \
             to sign app.apk: the key is passphrase-protected and none of \
             NFPM_PKGS_apk_PASSPHRASE, NFPM_PKGS_PASSPHRASE, NFPM_PASSPHRASE is set"
        ),
        "{err}"
    );
}

#[test]
fn a_blank_key_with_a_signed_package_fails_naming_package_config_path_crate_and_variable() {
    let config = signing_config("{{ .Env.GPG_KEY_PATH }}", "{{ .Env.APK_KEY_PATH }}");
    let mut f = Fixture::new(TestContextBuilder::new().crates(vec![app_crate(&config)]));
    f.ctx.template_vars_mut().set_env("GPG_KEY_PATH", "  ");
    f.ctx.template_vars_mut().set_env("APK_KEY_PATH", "");
    f.add_all("signed");
    let err = format!("{:#}", f.run().unwrap_err());
    assert_eq!(
        err,
        format!(
            "package-sign: nfpms[0].deb.signature.key_file (crate 'app') renders blank; app.deb \
             carries a signature made by key {FIXTURE_KEY_ID}, which is not the release key. Set \
             GPG_KEY_PATH on the publish runner, or pass --skip=sign to publish the packages \
             unsigned."
        )
    );
    assert_eq!(f.bytes("app.deb"), fixture("signed.deb"));
    assert!(!EmbeddedSignatureRecord::path(f.dist.path()).exists());

    // A package built unsigned under the same blank key is what a build
    // with that key gives, so it is left.
    let mut f = Fixture::new(TestContextBuilder::new().crates(vec![app_crate(&config)]));
    f.ctx.template_vars_mut().set_env("GPG_KEY_PATH", "");
    f.ctx.template_vars_mut().set_env("APK_KEY_PATH", "");
    f.add_all("unsigned");
    f.run().unwrap();
    assert_eq!(f.bytes("app.deb"), fixture("unsigned.deb"));
    assert!(!EmbeddedSignatureRecord::path(f.dist.path()).exists());
}

#[test]
fn a_key_file_that_does_not_render_fails_naming_the_variable() {
    // An unset variable renders blank; a template the engine refuses is the
    // render that fails.
    let config = signing_config(
        "{{ .Env.GPG_KEY_PATH }}",
        "{{ .Env.APK_KEY_PATH | no_such_filter }}",
    );
    let mut f = Fixture::new(
        TestContextBuilder::new()
            .sealed_env()
            .crates(vec![app_crate(&config)]),
    );
    f.add("signed.apk", "app.apk", "apk", "app", Some("pkgs"));
    let err = format!("{:#}", f.run().unwrap_err());
    assert!(
        err.starts_with(
            "package-sign: nfpms[0].apk.signature.key_file (crate 'app') does not render: "
        ),
        "{err}"
    );
    assert!(
        err.ends_with(
            "; app.apk carries a signature made by key fixture.rsa.pub, which is not the release \
             key. Set APK_KEY_PATH on the publish runner, or pass --skip=sign to publish the \
             packages unsigned."
        ),
        "{err}"
    );
    assert!(err.contains("APK_KEY_PATH"), "{err}");
    assert_eq!(f.bytes("app.apk"), fixture("signed.apk"));
}

#[cfg(unix)]
#[test]
fn a_signer_past_its_timeout_is_ended_and_the_error_names_the_timeout_key() {
    let stubs = tempfile::tempdir().unwrap();
    let stub = stubs.path().join("slow-gpg");
    anodizer_core::test_helpers::fake_tool::write_executable_script(&stub, "#!/bin/sh\nsleep 30\n");
    let config = r#"
- id: pkgs
  formats: [deb]
  timeout: 300ms
  deb: { signature: { key_file: "/nonexistent/release.asc" } }
"#;
    let mut f = Fixture::new(TestContextBuilder::new().crates(vec![app_crate(config)]));
    f.add("signed.deb", "app.deb", "deb", "app", Some("pkgs"));
    let started = std::time::Instant::now();
    let err = run_with(
        &mut f.ctx,
        &Tools {
            gpg: stub.display().to_string(),
            openssl: "openssl".to_string(),
        },
    )
    .unwrap_err();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "the signer was left running"
    );
    assert!(anodizer_core::run::is_tool_timeout(&err), "{err:#}");
    let text = format!("{err:#}");
    assert!(
        text.contains(
            "did not finish within 300ms and was killed; raise nfpms[0].timeout (crate 'app')"
        ),
        "{text}"
    );
    assert_eq!(f.bytes("app.deb"), fixture("signed.deb"));
}

#[test]
fn a_run_whose_every_package_consumer_is_deselected_skips_with_one_line() {
    assert_eq!(
        package_consumers(),
        [
            "artifactory",
            "uploads",
            "cloudsmith",
            "github-release",
            "gemfury",
            "blob"
        ]
    );
    let config = signing_config("{{ .Env.NO_SUCH_KEY }}", "{{ .Env.NO_SUCH_KEY }}");
    let mut f = Fixture::new(
        TestContextBuilder::new()
            .crates(vec![app_crate(&config)])
            .publisher_allowlist(vec![
                "npm".to_string(),
                "pypi".to_string(),
                "cargo".to_string(),
            ]),
    );
    f.add_all("signed");
    f.run().unwrap();
    assert_eq!(
        f.lines(),
        ["skipped package-sign — no selected publisher uploads a package"]
    );
    assert_eq!(f.bytes("app.deb"), fixture("signed.deb"));
    assert!(publish_env_requirements(&f.ctx).is_empty());

    let deselected = |allow: &[&str], skip: &[&str], configure: &dyn Fn(&mut Config)| {
        let mut ctx = TestContextBuilder::new()
            .crates(vec![app_crate(&config)])
            .publisher_allowlist(allow.iter().map(|s| s.to_string()).collect())
            .skip_stages(skip.iter().map(|s| s.to_string()).collect())
            .build();
        configure(&mut ctx.config);
        packages_fully_deselected(&ctx)
    };
    let plain = |_: &mut Config| {};
    assert!(
        !deselected(&[], &[], &plain),
        "no selection keeps every consumer"
    );
    for consumer in package_consumers() {
        assert!(!deselected(&[consumer], &[], &plain), "{consumer}");
    }
    assert!(deselected(
        &[],
        &[
            "artifactory",
            "uploads",
            "cloudsmith",
            "github-release",
            "gemfury",
            "blob",
            "docker"
        ],
        &plain
    ));
    // A docker build context can hold a package.
    let with_docker = |config: &mut Config| {
        config.crates[0].dockers_v2 = Some(vec![Default::default()]);
    };
    assert!(deselected(&["docker"], &[], &plain));
    assert!(!deselected(&["docker"], &[], &with_docker));
    // A custom publisher takes packages unless its artifact_types leave
    // them out.
    let custom = |types: Option<Vec<&'static str>>| {
        move |config: &mut Config| {
            config.publishers = Some(vec![anodizer_core::config::PublisherConfig {
                name: Some("my-cdn".to_string()),
                cmd: "true".to_string(),
                artifact_types: types
                    .clone()
                    .map(|t| t.into_iter().map(String::from).collect()),
                ..Default::default()
            }]);
        }
    };
    assert!(!deselected(&["my-cdn"], &[], &custom(None)));
    assert!(!deselected(
        &["my-cdn"],
        &[],
        &custom(Some(vec!["linux_package"]))
    ));
    assert!(deselected(&["my-cdn"], &[], &custom(Some(vec!["archive"]))));
    assert!(deselected(&["cargo"], &[], &custom(None)));
}

#[test]
fn a_dry_run_writes_nothing_and_counts_the_packages() {
    let config = signing_config("/keys/release.asc", "/keys/apk.pem");
    let mut f = Fixture::new(
        TestContextBuilder::new()
            .crates(vec![app_crate(&config)])
            .dry_run(true),
    );
    f.add_all("signed");
    f.run().unwrap();
    assert_eq!(f.lines(), ["(dry-run) would re-sign 3 packages"]);
    for ext in ["deb", "rpm", "apk"] {
        assert_eq!(
            f.bytes(&format!("app.{ext}")),
            fixture(&format!("signed.{ext}"))
        );
    }
    assert!(!EmbeddedSignatureRecord::path(f.dist.path()).exists());
    assert!(f.artifact("app.deb").metadata.contains_key("sha256"));

    let mut f = Fixture::new(
        TestContextBuilder::new()
            .crates(vec![app_crate(&config)])
            .dry_run(true)
            .skip_stages(vec!["sign".to_string()]),
    );
    f.add("signed.deb", "app.deb", "deb", "app", Some("pkgs"));
    f.run().unwrap();
    assert_eq!(
        f.lines(),
        ["(dry-run) would strip the embedded signature of 1 package"]
    );
    assert_eq!(f.bytes("app.deb"), fixture("signed.deb"));
}

/// A run that would write a package again while the checksum stage is
/// skipped stops before it writes anything: the checksum files would keep
/// the digest of the bytes the dist held.
#[test]
fn a_run_that_skips_checksum_refuses_to_write_a_package_again() {
    let config = signing_config("{{ .Env.NO_SUCH_KEY }}", "{{ .Env.NO_SUCH_KEY }}");
    let mut f = Fixture::new(
        TestContextBuilder::new()
            .crates(vec![app_crate(&config)])
            .skip_stages(vec!["sign".to_string(), "checksum".to_string()]),
    );
    f.add("signed.deb", "app.deb", "deb", "app", Some("pkgs"));
    let error = format!("{:#}", f.run().unwrap_err());
    assert_eq!(
        error,
        "package-sign: this run writes the signature inside app.deb again, so the checksum \
         files must be rewritten; remove checksum from --skip"
    );
    assert_eq!(f.bytes("app.deb"), fixture("signed.deb"));
    assert!(!EmbeddedSignatureRecord::path(f.dist.path()).exists());

    let mut f = Fixture::new(
        TestContextBuilder::new()
            .crates(vec![app_crate(&config)])
            .skip_stages(vec!["sign".to_string(), "checksum".to_string()]),
    );
    f.add("unsigned.deb", "app.deb", "deb", "app", Some("pkgs"));
    f.run().unwrap();
    assert_eq!(f.bytes("app.deb"), fixture("unsigned.deb"));
}

#[test]
fn the_record_names_each_rewritten_package_and_keeps_its_preserved_digest() {
    if !tools_present(&["gpg", "openssl"]) {
        return;
    }
    let gpg_key = GpgTestKey::new("release@example.com", "");
    let apk_key = ApkTestKey::new(None);
    let config = signing_config(&gpg_key.secret(), &apk_key.private());
    let mut f = Fixture::new(TestContextBuilder::new().crates(vec![app_crate(&config)]));
    f.add_all("signed");
    f.run().unwrap();

    let scratch = tempfile::tempdir().unwrap();
    let sha256 = |bytes: &[u8]| {
        let path = scratch.path().join("digest-input");
        std::fs::write(&path, bytes).unwrap();
        format!(
            "sha256:{}",
            anodizer_core::hashing::sha256_file(&path).unwrap()
        )
    };
    let entry = |ext: &str, format: PackageFormat, key: &str| {
        let preserved = fixture(&format!("signed.{ext}"));
        serde_json::json!({
            "path": format!("linux/app.{ext}"),
            "format": ext,
            "preserved_sha256": sha256(&preserved),
            "unsigned_sha256": format!("sha256:{}", sig::unsigned_sha256(format, &preserved).unwrap()),
            "action": "resigned",
            "key": key,
        })
    };
    assert_eq!(
        f.record(),
        serde_json::json!({
            "version": 1,
            "packages": [
                entry("deb", PackageFormat::Deb, &gpg_key.key_id),
                entry("rpm", PackageFormat::Rpm, &gpg_key.key_id),
                entry("apk", PackageFormat::Apk, "release.rsa.pub"),
            ],
        })
    );
    let record = EmbeddedSignatureRecord::read(f.dist.path())
        .unwrap()
        .unwrap();
    assert_eq!(
        record.package("linux/app.rpm").map(|p| p.action),
        Some(SignatureAction::Resigned)
    );

    // A later run that strips keeps the digest the dist first held.
    let Fixture { dist, .. } = f;
    let mut f = Fixture::over(
        dist,
        TestContextBuilder::new()
            .crates(vec![app_crate(&config)])
            .skip_stages(vec!["sign".to_string()]),
    );
    for ext in ["deb", "rpm", "apk"] {
        let path = f.path(&format!("app.{ext}"));
        f.ctx.artifacts.add(Artifact {
            kind: ArtifactKind::LinuxPackage,
            name: String::new(),
            path,
            target: None,
            crate_name: "app".to_string(),
            metadata: std::collections::HashMap::from([
                ("format".to_string(), ext.to_string()),
                ("id".to_string(), "pkgs".to_string()),
            ]),
            size: None,
        });
    }
    f.run().unwrap();
    let deb = &f.record()["packages"][0];
    assert_eq!(deb["action"], "stripped");
    assert_eq!(deb["preserved_sha256"], sha256(&fixture("signed.deb")));
    assert!(deb.get("key").is_none(), "{deb}");
    assert_eq!(f.record()["packages"].as_array().unwrap().len(), 3);
}

#[test]
fn each_package_is_signed_with_the_key_of_its_own_crates_entry_in_every_config_mode() {
    use anodizer_core::test_helpers::tag_families::{
        SCOPE_MODES, in_workspaces, scope_mode_config, scope_mode_ctx, scope_mode_version,
        two_family_repo,
    };
    if !tools_present(&["gpg"]) {
        return;
    }
    let keys = tempfile::tempdir().unwrap();
    let key_a = GpgTestKey::new("a@example.com", "");
    let key_b = GpgTestKey::new("b@example.com", "");
    let repo = two_family_repo();

    for mode in SCOPE_MODES.into_iter().chain(["workspaces"]) {
        let base = if mode == "workspaces" {
            "per-crate"
        } else {
            mode
        };
        // Each crate's entry `one` reads a key file named after the crate
        // and the version it releases under, so a render in another crate's
        // scope finds no file.
        let template = format!(
            "{}/{{{{ .CrateName }}}}-{{{{ .Version }}}}-{{{{ .Env.SLOT }}}}.asc",
            keys.path().display()
        );
        let config = scope_mode_config(base, |c| {
            c.nfpms = Some(nfpms(&format!(
                r#"
- id: one
  formats: [deb]
  deb: {{ signature: {{ key_file: "{one}" }} }}
- id: two
  formats: [deb, rpm]
  deb: {{ signature: {{ key_file: "{two}" }} }}
- formats: [rpm]
"#,
                one = template.replace("SLOT", "ONE"),
                two = template.replace("SLOT", "TWO"),
            )));
        });
        let config = if mode == "workspaces" {
            in_workspaces(config, "", &[])
        } else {
            config
        };
        let crates: Vec<String> = config
            .crate_universe()
            .iter()
            .map(|c| c.name.clone())
            .collect();
        let dist = tempfile::tempdir().unwrap();
        let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
        ctx.config.dist = dist.path().to_path_buf();
        ctx.template_vars_mut().set_env("ONE", "one");
        ctx.template_vars_mut().set_env("TWO", "two");
        let mut expected = Vec::new();
        for (n, krate) in crates.iter().enumerate() {
            let version = scope_mode_version(base, krate);
            // The crates take the two keys in opposite order.
            let (one, two) = if n % 2 == 0 {
                (&key_a, &key_b)
            } else {
                (&key_b, &key_a)
            };
            for (slot, key) in [("one", one), ("two", two)] {
                std::fs::copy(
                    key.secret(),
                    keys.path().join(format!("{krate}-{version}-{slot}.asc")),
                )
                .unwrap();
                let path = dist.path().join(krate).join(format!("{slot}.deb"));
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, fixture("signed.deb")).unwrap();
                ctx.artifacts.add(Artifact {
                    kind: ArtifactKind::LinuxPackage,
                    name: String::new(),
                    path: path.clone(),
                    target: None,
                    crate_name: krate.clone(),
                    metadata: std::collections::HashMap::from([
                        ("format".to_string(), "deb".to_string()),
                        ("id".to_string(), slot.to_string()),
                    ]),
                    size: None,
                });
                expected.push((path, key.key_id.clone()));
            }
            // The entry without an id has no signature block, and entry
            // `two` has none for rpm: both rpms stay as they are.
            for id in [None, Some("two")] {
                let path = dist
                    .path()
                    .join(krate)
                    .join(format!("{}.rpm", id.unwrap_or("plain")));
                std::fs::write(&path, fixture("signed.rpm")).unwrap();
                let mut metadata =
                    std::collections::HashMap::from([("format".to_string(), "rpm".to_string())]);
                if let Some(id) = id {
                    metadata.insert("id".to_string(), id.to_string());
                }
                ctx.artifacts.add(Artifact {
                    kind: ArtifactKind::LinuxPackage,
                    name: String::new(),
                    path: path.clone(),
                    target: None,
                    crate_name: krate.clone(),
                    metadata,
                    size: None,
                });
                expected.push((path, FIXTURE_KEY_ID.to_string()));
            }
        }
        run_with(&mut ctx, &Tools::default()).unwrap_or_else(|e| panic!("{mode}: {e:#}"));
        for (path, key_id) in expected {
            let format = if path.extension().unwrap() == "deb" {
                PackageFormat::Deb
            } else {
                PackageFormat::Rpm
            };
            assert_eq!(
                issuer(format, &std::fs::read(&path).unwrap()),
                [key_id],
                "{mode}: {}",
                path.display()
            );
        }
        assert_eq!(
            ctx.template_vars().get("Version").map(String::as_str),
            Some("1.0.0"),
            "{mode}: the run's own scope is restored"
        );
    }
}

#[test]
fn an_unsigned_msix_under_a_signature_block_is_refused() {
    let config = r#"
- id: win
  formats: [msix]
  msix: { signature: { pfx_file: "{{ .Env.PFX }}" } }
- id: plain
  formats: [msix]
"#;
    let run = |bytes: &[u8], id: &str, skip: &[&str]| {
        let mut f = Fixture::new(
            TestContextBuilder::new()
                .crates(vec![app_crate(config)])
                .skip_stages(skip.iter().map(|s| s.to_string()).collect()),
        );
        f.add("unsigned.deb", "app.msix", "msix", "app", Some(id));
        std::fs::write(f.path("app.msix"), bytes).unwrap();
        f.run().map_err(|e| format!("{e:#}"))
    };
    assert_eq!(
        run(b"PK\x03\x04 AppxManifest.xml", "win", &[]).unwrap_err(),
        "package-sign: app.msix was built without the release certificate and anodizer cannot \
         sign an msix at publish; build it with nfpms[0].msix.signature.pfx_file available, or \
         pass --skip=sign"
    );
    run(b"PK\x03\x04 AppxManifest.xml AppxSignature.p7x", "win", &[]).unwrap();
    run(b"PK\x03\x04 AppxManifest.xml", "win", &["sign"]).unwrap();
    run(b"PK\x03\x04 AppxManifest.xml", "plain", &[]).unwrap();
}

/// A `gpg` that reads `home` as its keyring, the way a runner's `GNUPGHOME`
/// does for the real one.
#[cfg(unix)]
fn gpg_with_home(dir: &Path, home: &Path) -> Tools {
    let wrapper = dir.join("gpg-with-home");
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &wrapper,
        &format!(
            "#!/bin/sh\nexec gpg --homedir '{}' \"$@\"\n",
            home.display()
        ),
    );
    Tools {
        gpg: wrapper.display().to_string(),
        openssl: "openssl".to_string(),
    }
}

#[cfg(unix)]
#[test]
fn a_source_rpm_is_signed_with_the_named_key_of_the_runners_keyring() {
    if !tools_present(&["gpg"]) {
        return;
    }
    let key = GpgTestKey::new("srpm@example.com", "");
    let tools = gpg_with_home(key.dir.path(), &key.home());
    for (source, payload_signature) in [("unsigned.rpm", false), ("signed.rpm", true)] {
        let mut f =
            Fixture::new(TestContextBuilder::new().crates(vec![app_crate("- formats: [deb]\n")]));
        f.ctx.config.srpms = Some(
            serde_yaml_ng::from_str(
                "enabled: true\nsignature: { key_file: \"{{ .Env.SRPM_KEY }}\" }\n",
            )
            .unwrap(),
        );
        f.ctx
            .template_vars_mut()
            .set_env("SRPM_KEY", "srpm@example.com");
        f.add(source, "app-1.0.0-1.src.rpm", "src.rpm", "app", None);
        run_with(&mut f.ctx, &tools).unwrap();

        let bytes = f.bytes("app-1.0.0-1.src.rpm");
        let Some(EmbeddedSignature::Rpm {
            header: Some(header),
            header_and_payload,
        }) = sig::read(PackageFormat::Rpm, &bytes).unwrap()
        else {
            panic!("{source}: no header signature");
        };
        // rpmbuild writes an RSA signature under the RSA tags, and a header
        // and payload signature only where the package had one.
        assert_eq!(header.tag, 268, "{source}");
        assert_eq!(
            header_and_payload.as_ref().map(|s| s.tag),
            payload_signature.then_some(1002),
            "{source}"
        );
        assert_eq!(
            issuer(PackageFormat::Rpm, &bytes),
            std::slice::from_ref(&key.key_id)
        );
        assert!(gpg_accepts(&key, PackageFormat::Rpm, &bytes), "{source}");
        if let Some(report) = key.rpm_checks(&f.path("app-1.0.0-1.src.rpm")) {
            assert!(
                report.contains("signatures OK"),
                "{source} rpm -K: {report}"
            );
        }
        assert_eq!(f.record()["packages"][0]["format"], "src.rpm");

        f.recapture();
        run_with(&mut f.ctx, &tools).unwrap();
        assert!(
            f.lines().contains(&format!(
                "app-1.0.0-1.src.rpm already carries key {}",
                key.key_id
            )),
            "{:?}",
            f.lines()
        );
        assert_eq!(f.bytes("app-1.0.0-1.src.rpm"), bytes);
    }
}

#[test]
fn the_publish_requirements_name_the_signers_and_what_each_key_reads() {
    let config = signing_config("{{ .Env.GPG_KEY_PATH }}", "{{ .Env.APK_KEY_PATH }}");
    let shown = |ctx: &Context| {
        publish_env_requirements(ctx)
            .iter()
            .map(|r| format!("{r:?}"))
            .collect::<Vec<_>>()
    };
    let ctx = TestContextBuilder::new()
        .crates(vec![app_crate(&config)])
        .build();
    assert_eq!(
        shown(&ctx),
        [
            r#"EnvAllOf { vars: ["GPG_KEY_PATH"] }"#,
            r#"EnvAllOf { vars: ["GPG_KEY_PATH"] }"#,
            r#"EnvAllOf { vars: ["APK_KEY_PATH"] }"#,
            r#"Tool { name: "gpg" }"#,
            r#"Tool { name: "openssl" }"#,
        ]
    );

    let mut ctx = TestContextBuilder::new()
        .crates(vec![app_crate("- formats: [deb]\n")])
        .build();
    assert!(
        shown(&ctx).is_empty(),
        "no signature block asks for nothing"
    );
    ctx.config.srpms = Some(
        serde_yaml_ng::from_str("signature: { key_file: \"{{ .Env.SRPM_KEY }}\" }\n").unwrap(),
    );
    assert_eq!(
        shown(&ctx),
        [
            r#"EnvAllOf { vars: ["SRPM_KEY"] }"#,
            r#"Tool { name: "gpg" }"#
        ]
    );

    let ctx = TestContextBuilder::new()
        .crates(vec![app_crate(&config)])
        .skip_stages(vec!["sign".to_string()])
        .build();
    assert!(shown(&ctx).is_empty(), "--skip=sign");
}

/// Acceptance run over real packages, outside the suite: with
/// `PACKAGE_SIGN_ACCEPTANCE_DIR` naming a directory of `.deb`, `.rpm` and
/// `.apk` files, signs each in place with new RSA keys and leaves
/// `public.asc` and `release.rsa.pub` beside them for `rpm -K`, `gpg
/// --verify` and `apk add` to check on their own distributions.
#[test]
#[ignore = "signs the packages of PACKAGE_SIGN_ACCEPTANCE_DIR in place"]
fn packages_of_the_acceptance_directory_are_signed_in_place() {
    let Some(dir) = std::env::var_os("PACKAGE_SIGN_ACCEPTANCE_DIR").map(PathBuf::from) else {
        eprintln!("skipped: PACKAGE_SIGN_ACCEPTANCE_DIR is not set");
        return;
    };
    let gpg_key = GpgTestKey::new("release@example.com", "");
    let apk_key = ApkTestKey::new(None);
    let mut ctx = TestContextBuilder::new()
        .tag("v1.0.0")
        .dist(dir.clone())
        .crates(vec![app_crate(&signing_config(
            &gpg_key.secret(),
            &apk_key.private(),
        ))])
        .build();
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        let Some(format) = path
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| ["deb", "rpm", "apk"].contains(e))
            .map(str::to_string)
        else {
            continue;
        };
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::LinuxPackage,
            name: String::new(),
            path,
            target: None,
            crate_name: "app".to_string(),
            metadata: std::collections::HashMap::from([
                ("format".to_string(), format),
                ("id".to_string(), "pkgs".to_string()),
            ]),
            size: None,
        });
    }
    run_with(&mut ctx, &Tools::default()).unwrap();
    std::fs::copy(gpg_key.public(), dir.join("public.asc")).unwrap();
    std::fs::copy(
        apk_key.dir.path().join("apk.pub"),
        dir.join("release.rsa.pub"),
    )
    .unwrap();
}
