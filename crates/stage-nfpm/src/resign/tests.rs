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
use anodizer_core::test_helpers::package_signing::{
    config_path, gpg_in_home, gpg_path, package_fixture as fixture, tools_present,
};

use super::signing::signed_pairs;
use super::*;

/// The key id of the RSA key `signed.deb` and `signed.rpm` carry.
const FIXTURE_KEY_ID: &str = "756E1671132663A9";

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

/// The gpg option that makes a key a day old, as a release key is older
/// than the run that signs with it, so no test waits for the clock to
/// leave the key's creation second before it signs.
fn made_a_day_ago() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    format!("--faked-system-time={}", now - 86_400)
}

/// A gpg key made in a home of its own, exported to `secret.asc` and
/// `public.asc`.
pub(super) struct GpgTestKey {
    pub(super) dir: tempfile::TempDir,
    pub(super) key_id: String,
}

impl GpgTestKey {
    fn new(email: &str, passphrase: &str) -> Self {
        Self::of_algorithm(email, passphrase, "rsa2048")
    }

    /// A key of `algorithm`, as `gpg --quick-gen-key` names it (`rsa2048`,
    /// `ed25519`, `nistp256`).
    pub(super) fn of_algorithm(email: &str, passphrase: &str, algorithm: &str) -> Self {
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
            let mut cmd = gpg_in_home(&home);
            cmd.args([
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
        gpg(&[
            &made_a_day_ago(),
            "--quick-gen-key",
            email,
            algorithm,
            "sign",
            "never",
        ]);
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

    /// Add a signing subkey, export the key again and return the subkey's
    /// key id.
    fn add_signing_subkey(&self) -> String {
        let gpg = |args: &[&str]| {
            let mut cmd = gpg_in_home(&self.home());
            cmd.args([
                "--batch",
                "--no-tty",
                "--pinentry-mode",
                "loopback",
                "--passphrase",
                "",
            ]);
            cmd.args(args);
            run_ok(&mut cmd)
        };
        let listing = String::from_utf8(gpg(&["--with-colons", "--list-secret-keys"])).unwrap();
        let fingerprint = listing
            .lines()
            .find_map(|l| l.strip_prefix("fpr:"))
            .and_then(|l| l.split(':').find(|f| !f.is_empty()))
            .unwrap()
            .to_string();
        gpg(&[
            &made_a_day_ago(),
            "--quick-add-key",
            &fingerprint,
            "rsa2048",
            "sign",
            "never",
        ]);
        let listing = String::from_utf8(gpg(&["--with-colons", "--list-secret-keys"])).unwrap();
        std::fs::write(
            self.dir.path().join("secret.asc"),
            gpg(&["--armor", "--export-secret-keys"]),
        )
        .unwrap();
        std::fs::write(self.public(), gpg(&["--armor", "--export"])).unwrap();
        gpg::parse_secret_keys(&listing).key_ids[1].clone()
    }

    /// The creation time gpg reports for each signature packet in `signature`.
    fn signature_times(&self, signature: &[u8]) -> Vec<i64> {
        let path = self.dir.path().join("times.sig");
        std::fs::write(&path, signature).unwrap();
        let listing = run_ok(
            Command::new("gpg")
                .arg("--list-packets")
                .arg(gpg_path(&path)),
        );
        String::from_utf8(listing)
            .unwrap()
            .lines()
            .filter_map(|l| l.split("created ").nth(1))
            .filter_map(|l| l.split(',').next()?.trim().parse().ok())
            .collect()
    }

    pub(super) fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    pub(super) fn secret(&self) -> String {
        config_path(&self.dir.path().join("secret.asc"))
    }

    pub(super) fn public(&self) -> PathBuf {
        self.dir.path().join("public.asc")
    }

    /// Whether the real gpg, holding only this key, accepts `signature`
    /// over `message`.
    fn gpg_verifies(&self, message: &[u8], signature: &[u8]) -> bool {
        let message_path = self.dir.path().join("m.bin");
        let signature_path = self.dir.path().join("s.bin");
        std::fs::write(&message_path, message).unwrap();
        std::fs::write(&signature_path, signature).unwrap();
        gpg_in_home(&self.home())
            .args(["--batch", "--no-tty", "--verify"])
            .arg(gpg_path(&signature_path))
            .arg(gpg_path(&message_path))
            .output()
            .unwrap()
            .status
            .success()
    }

    /// Whether `rpm -Kv`, with this key imported into a database of its
    /// own, reports a good signature by this key on the package and no bad
    /// one. `None`, with a message, when `rpm` is absent: CI installs it on
    /// the coverage job alone, so its absence fails no run, and the layout
    /// rpm writes is held without it by the `rpmbuild-*` fixtures of
    /// `anodizer_core::package_signature`.
    fn rpm_accepts(&self, package: &Path) -> Option<Result<(), String>> {
        if Command::new("rpm").arg("--version").output().is_err() {
            eprintln!("skipped the rpm -Kv check: rpm is not installed");
            return None;
        }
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
            .arg("-Kv")
            .arg(package)
            .output()
            .unwrap();
        let report = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Some(if rpm_signature_verdict(&report, &self.key_id) {
            Ok(())
        } else {
            Err(report)
        })
    }
}

/// Whether an `rpm -Kv` report holds a signature line by `key_id` that
/// ends `: OK`, and no signature line with any other verdict. A digest line
/// (`Header SHA256 digest: OK`) is no signature verdict: rpm prints those
/// for an unsigned package too.
///
/// ```text
/// Header OpenPGP V4 RSA/SHA256 signature, key fingerprint: 6a48…664c7a28: OK   (rpm 6, key imported)
/// Header OpenPGP V4 RSA/SHA256 signature, key ID 756e1671132663a9: NOKEY       (rpm 6, key unknown)
/// Header V4 RSA/SHA256 Signature, key ID 132663a9: OK                          (rpm 4)
/// ```
pub(super) fn rpm_signature_verdict(report: &str, key_id: &str) -> bool {
    let key_id = key_id.to_lowercase();
    // rpm 4 prints the last eight hex digits of the key id.
    let short = &key_id[key_id.len().saturating_sub(8)..];
    let signatures: Vec<String> = report
        .lines()
        .map(|line| line.trim().to_lowercase())
        .filter(|line| line.contains("signature, key "))
        .collect();
    !signatures.is_empty()
        && signatures
            .iter()
            .all(|line| line.ends_with(": ok") && line.contains(&format!("{short}: ok")))
}

impl Drop for GpgTestKey {
    fn drop(&mut self) {
        let _ = Command::new("gpgconf")
            .arg("--homedir")
            .arg(gpg_path(&self.home()))
            .args(["--kill", "gpg-agent"])
            .output();
    }
}

/// An RSA key openssl made, with its public half beside it.
pub(super) struct ApkTestKey {
    pub(super) dir: tempfile::TempDir,
}

impl ApkTestKey {
    pub(super) fn new(passphrase: Option<&str>) -> Self {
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

    pub(super) fn private(&self) -> String {
        config_path(&self.dir.path().join("apk.pem"))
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

fn nfpms(yaml: &str) -> Vec<NfpmConfig> {
    serde_yaml_ng::from_str(yaml).expect("nfpms yaml")
}

pub(super) fn app_crate(nfpms_yaml: &str) -> CrateConfig {
    CrateConfig {
        name: "app".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        nfpms: Some(nfpms(nfpms_yaml)),
        ..Default::default()
    }
}

/// A dist holding fixtures, and the context of a publish run over it.
pub(super) struct Fixture {
    dist: tempfile::TempDir,
    pub(super) ctx: Context,
    capture: LogCapture,
}

impl Fixture {
    pub(super) fn new(builder: TestContextBuilder) -> Self {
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
        self.register(name, format, crate_name, id);
    }

    /// Register the file `name` the dist already holds as a package of
    /// `crate_name` built by the nfpm entry `id`.
    fn register(&mut self, name: &str, format: &str, crate_name: &str, id: Option<&str>) {
        let path = self.dist.path().join("linux").join(name);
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
    pub(super) fn add_all(&mut self, stem: &str) {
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

    pub(super) fn path(&self, name: &str) -> PathBuf {
        self.dist.path().join("linux").join(name)
    }

    pub(super) fn run(&mut self) -> Result<()> {
        run_with(&mut self.ctx, &Tools::default())
    }

    fn lines(&self) -> Vec<String> {
        self.capture
            .all_messages()
            .into_iter()
            .map(|(_, m)| m)
            .collect()
    }

    /// The stage's own result and warning lines, without the signer
    /// output a verbose run shows beside them.
    fn results(&self) -> Vec<String> {
        use anodizer_core::log::LogLevel;
        self.capture
            .all_messages()
            .into_iter()
            .filter(|(level, m)| {
                matches!(level, LogLevel::Status | LogLevel::Warn) && !m.starts_with("gpg:")
            })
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
pub(super) fn signing_config(gpg_key: &str, apk_key: &str) -> String {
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
fn the_secret_key_listing_gives_every_key_and_the_creation_time_of_the_one_that_signs() {
    let listing = "sec:u:2048:1:AAAAAAAAAAAAAAAA:1600000000:::u:::scESC:::+:::23::0:\n\
                   fpr:::::::::0000000000000000000000000000000000000000:\n\
                   uid:u::::1600000000::X::release::::::::::0:\n\
                   ssb:u:2048:1:bbbbbbbbbbbbbbbb:1700000000::::::s:::+:::23:\n\
                   ssb:u:2048:1:CCCCCCCCCCCCCCCC:1800000000::::::e:::+:::23:\n";
    let keys = gpg::parse_secret_keys(listing);
    let key = |id: &str, created, signs| gpg::SecretKey {
        id: id.to_string(),
        created,
        signs,
    };
    assert_eq!(
        keys,
        gpg::SecretKeys {
            key_ids: vec![
                "AAAAAAAAAAAAAAAA".to_string(),
                "BBBBBBBBBBBBBBBB".to_string(),
                "CCCCCCCCCCCCCCCC".to_string(),
            ],
            primaries: 1,
            keys: vec![
                key("AAAAAAAAAAAAAAAA", 1_600_000_000, true),
                key("BBBBBBBBBBBBBBBB", 1_700_000_000, true),
                key("CCCCCCCCCCCCCCCC", 1_800_000_000, false),
            ],
        }
    );
    // gpg signs with the newest key that can sign; the newer encryption
    // subkey does not move the signing time.
    assert_eq!(keys.signer_creation(None), 1_700_000_000);
    // A key picked by its id, a short id or a fingerprint signs itself.
    for selected in [
        "AAAAAAAAAAAAAAAA",
        "0xaaaaaaaaaaaaaaaa",
        "AAAAAAAA",
        "0000000000000000000000000000AAAAAAAAAAAAAAAA",
    ] {
        assert_eq!(
            keys.signer_creation(Some(selected)),
            1_600_000_000,
            "{selected}"
        );
    }
    // A listing without the capability column: the newest key of all.
    let bare = gpg::parse_secret_keys(
        "sec:u:2048:1:AAAAAAAAAAAAAAAA:5:\nssb:u:2048:1:BBBBBBBBBBBBBBBB:9:\n",
    );
    assert_eq!(bare.signer_creation(None), 9);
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
    if let Some(verdict) = gpg_key.rpm_accepts(&f.path("app.rpm")) {
        verdict.unwrap_or_else(|report| panic!("rpm -Kv: {report}"));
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
    if let Some(verdict) = gpg_key.rpm_accepts(&f.path("app.rpm")) {
        verdict.unwrap_or_else(|report| panic!("rpm -Kv: {report}"));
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

/// Whether two signings of one message with one key at one time give the
/// same signature bytes, by key algorithm, as observed with GnuPG 2.4.8
/// (libgcrypt 1.12.0). A gpg that gives other bytes on a second signing
/// fails the test below for that algorithm, and its entry here then reads
/// `false`: the test holds the unsigned digest, both signatures and the
/// second run over one dist in either case.
const SAME_SIGNATURE_BYTES: [(&str, bool); 3] =
    [("rsa2048", true), ("ed25519", true), ("nistp256", true)];

#[test]
fn resigning_twice_from_the_same_input_gives_the_same_bytes() {
    if !tools_present(&["gpg", "openssl"]) {
        return;
    }
    let apk_key = ApkTestKey::new(None);
    let srpm = "app-1.0.0-1.src.rpm";
    for (algorithm, same_bytes) in SAME_SIGNATURE_BYTES {
        let gpg_key = GpgTestKey::of_algorithm("release@example.com", "", algorithm);
        // The source rpm is signed from the runner's keyring, which a
        // wrapper script stands in for.
        #[cfg(unix)]
        let tools = gpg_with_gnupghome(gpg_key.dir.path(), &gpg_key.home());
        #[cfg(not(unix))]
        let tools = Tools::default();
        let mut names = vec![
            ("app.deb", PackageFormat::Deb),
            ("app.rpm", PackageFormat::Rpm),
            ("app.apk", PackageFormat::Apk),
        ];
        if cfg!(unix) {
            names.push((srpm, PackageFormat::Rpm));
        }
        let mut dists = Vec::new();
        for _ in 0..2 {
            let mut f = Fixture::new(TestContextBuilder::new().crates(vec![app_crate(
                &signing_config(&gpg_key.secret(), &apk_key.private()),
            )]));
            f.add_all("signed");
            if cfg!(unix) {
                f.ctx.config.srpms = Some(
                    serde_yaml_ng::from_str(
                        "enabled: true\nsignature: { key_file: \"release@example.com\" }\n",
                    )
                    .unwrap(),
                );
                f.add("rpmbuild-v6.src.rpm", srpm, "src.rpm", "app", None);
            }
            run_with(&mut f.ctx, &tools).unwrap();
            dists.push(f);
            // A signature made a second later would differ were its time
            // the clock's.
            std::thread::sleep(std::time::Duration::from_millis(1100));
        }

        for (name, format) in &names {
            let (first, second) = (dists[0].bytes(name), dists[1].bytes(name));
            let what = format!("{name} signed by a {algorithm} key");
            assert_eq!(
                sig::unsigned_sha256(*format, &first).unwrap(),
                sig::unsigned_sha256(*format, &second).unwrap(),
                "{what}: the two runs differ outside the signature"
            );
            for bytes in [&first, &second] {
                let verifies = match format {
                    PackageFormat::Apk => apk_key.openssl_verifies(bytes),
                    _ => gpg_accepts(&gpg_key, *format, bytes),
                };
                assert!(verifies, "{what}");
            }
            // The apk is signed by the RSA key openssl holds, whatever the
            // gpg key is.
            if *format == PackageFormat::Apk || same_bytes {
                assert!(
                    first == second,
                    "{what}: two runs wrote different bytes\n{:02x?}\n{:02x?}",
                    sig::read(*format, &first).unwrap(),
                    sig::read(*format, &second).unwrap()
                );
            } else {
                assert!(first != second, "{what}: two runs wrote the same bytes");
            }
        }

        // A second run over one dist writes nothing, whatever the algorithm:
        // each package is found signed by the key.
        let f = &mut dists[0];
        let (before, record) = (
            names.iter().map(|(n, _)| f.bytes(n)).collect::<Vec<_>>(),
            f.record(),
        );
        f.recapture();
        run_with(&mut f.ctx, &tools).unwrap();
        let after: Vec<Vec<u8>> = names.iter().map(|(n, _)| f.bytes(n)).collect();
        assert!(
            before == after,
            "{algorithm}: a second run changed a package"
        );
        assert_eq!(f.record(), record, "{algorithm}");
        for (name, format) in &names {
            let key = match format {
                PackageFormat::Apk => "release.rsa.pub",
                _ => gpg_key.key_id.as_str(),
            };
            let line = format!("{name} already carries key {key}");
            assert!(f.results().contains(&line), "{line}: {:?}", f.results());
        }
    }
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
    let key_file = stubs.path().join("release.asc");
    std::fs::write(&key_file, "a key file the stub never reads").unwrap();
    let config = format!(
        r#"
- id: pkgs
  formats: [deb]
  timeout: 300ms
  deb: {{ signature: {{ key_file: "{}" }} }}
"#,
        config_path(&key_file)
    );
    let mut f = Fixture::new(TestContextBuilder::new().crates(vec![app_crate(&config)]));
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

    // A custom publisher without a name is selected as `publisher[<index>]`,
    // the name the release run gives it when it picks the ones to run.
    let unnamed = |config: &mut Config| {
        let publisher = |types: &str| anodizer_core::config::PublisherConfig {
            cmd: "true".to_string(),
            artifact_types: Some(vec![types.to_string()]),
            ..Default::default()
        };
        config.publishers = Some(vec![publisher("archive"), publisher("linux_package")]);
    };
    assert!(!deselected(&["publisher[1]"], &[], &unnamed));
    assert!(deselected(&["publisher[0]"], &[], &unnamed));
    let spelling = r#"p.name.clone().unwrap_or_else(|| format!("publisher[{i}]"))"#;
    for (file, source) in [
        ("consumers.rs", include_str!("consumers.rs")),
        (
            "pipeline_run.rs",
            include_str!("../../../cli/src/commands/release/pipeline_run.rs"),
        ),
    ] {
        assert!(
            source.contains(spelling),
            "{file} no longer names an unnamed custom publisher {spelling}"
        );
    }
}

/// A dry run goes as far as a real run short of writing: it counts the
/// packages a real run would write again, leaves out one that already
/// carries the release key, and names each package a real run stops at.
#[test]
fn a_dry_run_writes_nothing_counts_what_a_real_run_rewrites_and_names_what_it_fails_on() {
    // Key files that do not exist: no signer is started.
    let config = signing_config("/keys/release.asc", "/keys/apk.pem");
    let mut f = Fixture::new(
        TestContextBuilder::new()
            .crates(vec![app_crate(&config)])
            .dry_run(true),
    );
    f.add_all("signed");
    f.run().unwrap();
    assert_eq!(
        f.lines(),
        ["deb", "rpm", "apk"].map(|ext| format!(
            "a real run fails here: package-sign: the file nfpms[0].{ext}.signature.key_file \
             (crate 'app') names does not exist, so app.{ext} cannot be signed"
        ))
    );
    // The same config stops a real run at the first package.
    let mut real = Fixture::new(TestContextBuilder::new().crates(vec![app_crate(&config)]));
    real.add_all("signed");
    assert_eq!(
        format!("{:#}", real.run().unwrap_err()),
        "package-sign: the file nfpms[0].deb.signature.key_file (crate 'app') names does not \
         exist, so app.deb cannot be signed"
    );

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

    if !tools_present(&["gpg", "openssl"]) {
        return;
    }
    let gpg_key = GpgTestKey::new("release@example.com", "");
    let apk_key = ApkTestKey::new(None);
    let config = signing_config(&gpg_key.secret(), &apk_key.private());
    let mut f = Fixture::new(
        TestContextBuilder::new()
            .crates(vec![app_crate(&config)])
            .dry_run(true),
    );
    f.add_all("signed");
    f.run().unwrap();
    assert_eq!(f.results(), ["(dry-run) would re-sign 3 packages"]);
    for ext in ["deb", "rpm", "apk"] {
        assert_eq!(
            f.bytes(&format!("app.{ext}")),
            fixture(&format!("signed.{ext}"))
        );
    }
    assert!(!EmbeddedSignatureRecord::path(f.dist.path()).exists());
    assert!(f.artifact("app.deb").metadata.contains_key("sha256"));

    // After a real run signs the deb, a dry run counts only the other two.
    let Fixture { dist, .. } = f;
    let mut real = Fixture::over(
        dist,
        TestContextBuilder::new().crates(vec![app_crate(&config)]),
    );
    real.add("signed.deb", "app.deb", "deb", "app", Some("pkgs"));
    real.run().unwrap();
    let signed_deb = real.bytes("app.deb");
    let Fixture { dist, .. } = real;
    let mut f = Fixture::over(
        dist,
        TestContextBuilder::new()
            .crates(vec![app_crate(&config)])
            .dry_run(true),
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
    assert_eq!(
        f.results(),
        [
            format!("app.deb already carries key {}", gpg_key.key_id),
            "(dry-run) would re-sign 2 packages".to_string()
        ]
    );
    assert_eq!(f.bytes("app.deb"), signed_deb);
    assert!(
        !f.artifact("app.deb")
            .metadata
            .contains_key(EMBEDDED_SIGNATURE_KEY_META)
    );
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
            config_path(keys.path())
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
- id: broken
  formats: [msix]
  msix: { signature: { pfx_file: "{{ .Env.PFX" } }
"#;
    let run = |bytes: &[u8], id: &str, skip: &[&str], pfx: &str, dry_run: bool| {
        let mut f = Fixture::new(
            TestContextBuilder::new()
                .crates(vec![app_crate(config)])
                .dry_run(dry_run)
                .skip_stages(skip.iter().map(|s| s.to_string()).collect()),
        );
        f.ctx.template_vars_mut().set_env("PFX", pfx);
        f.add("unsigned.deb", "app.msix", "msix", "app", Some(id));
        std::fs::write(f.path("app.msix"), bytes).unwrap();
        f.run().map(|()| f.lines()).map_err(|e| format!("{e:#}"))
    };
    let unsigned = b"PK\x03\x04 AppxManifest.xml";
    let refusal = "package-sign: app.msix was built without the release certificate and anodizer \
                   cannot sign an msix at publish; build it with \
                   nfpms[0].msix.signature.pfx_file available, or pass --skip=sign";
    assert_eq!(
        run(unsigned, "win", &[], "release.pfx", false).unwrap_err(),
        refusal
    );
    // A dry run names the refusal and goes on, as it does for every other
    // package a real run stops at.
    assert_eq!(
        run(unsigned, "win", &[], "release.pfx", true).unwrap(),
        [format!("a real run fails here: {refusal}")]
    );
    // A certificate path that renders blank builds an unsigned msix from
    // scratch too.
    for blank in ["", "  "] {
        assert_eq!(run(unsigned, "win", &[], blank, false).unwrap(), [""; 0]);
    }
    let broken = run(unsigned, "broken", &[], "release.pfx", false).unwrap_err();
    assert!(
        broken.starts_with("package-sign: nfpms[2].msix.signature.pfx_file does not render: ")
            && broken.ends_with("(crate 'app')"),
        "{broken}"
    );
    run(
        b"PK\x03\x04 AppxManifest.xml AppxSignature.p7x",
        "win",
        &[],
        "release.pfx",
        false,
    )
    .unwrap();
    run(unsigned, "win", &["sign"], "release.pfx", false).unwrap();
    run(unsigned, "plain", &[], "release.pfx", false).unwrap();
}

/// A `gpg` that reads `home` as its keyring, the way a runner's `GNUPGHOME`
/// does for the real one.
#[cfg(unix)]
pub(super) fn gpg_with_home(dir: &Path, home: &Path) -> Tools {
    let wrapper = dir.join("gpg-with-home");
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &wrapper,
        &format!(
            "#!/bin/sh\nexec gpg --homedir '{}' \"$@\"\n",
            gpg_path(home)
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
        if let Some(verdict) = key.rpm_accepts(&f.path("app-1.0.0-1.src.rpm")) {
            verdict.unwrap_or_else(|report| panic!("{source} rpm -Kv: {report}"));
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

/// A package the key already signed whose reserved space holds anything but
/// zeros does not count as carrying the key and nothing else: the run signs
/// it again, which writes the reserve as zeros, and the result is the
/// package the first signing wrote.
#[cfg(unix)]
#[test]
fn a_source_rpm_whose_reserve_holds_other_bytes_is_signed_again_with_the_reserve_zeroed() {
    use anodizer_core::test_helpers::package_signing::rpm_reserve;
    if !tools_present(&["gpg"]) {
        return;
    }
    let key = GpgTestKey::new("srpm@example.com", "");
    let tools = gpg_with_home(key.dir.path(), &key.home());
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
    let name = "app-1.0.0-1.src.rpm";
    f.add("rpmbuild-v6.src.rpm", name, "src.rpm", "app", None);
    run_with(&mut f.ctx, &tools).unwrap();
    let signed = f.bytes(name);
    let reserve = rpm_reserve(&signed).expect("the signature left some of the reserve");
    assert!(signed[reserve.clone()].iter().all(|b| *b == 0));

    let mut filled = signed.clone();
    filled[reserve].fill(0xAA);
    std::fs::write(f.path(name), &filled).unwrap();
    f.recapture();
    run_with(&mut f.ctx, &tools).unwrap();
    let lines = f.lines();
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with(&format!("re-signed {name} "))),
        "{lines:?}"
    );
    assert!(
        !lines.iter().any(|l| l.contains("already carries")),
        "{lines:?}"
    );
    assert_eq!(f.bytes(name), signed, "the reserve is zeros again");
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

/// A `gpg` whose `GNUPGHOME` is `home`, as a runner's own keyring is found.
#[cfg(unix)]
fn gpg_with_gnupghome(dir: &Path, home: &Path) -> Tools {
    let wrapper = dir.join("gpg-with-gnupghome");
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &wrapper,
        &format!(
            "#!/bin/sh\nGNUPGHOME='{}' exec gpg \"$@\"\n",
            gpg_path(home)
        ),
    );
    Tools {
        gpg: wrapper.display().to_string(),
        openssl: "openssl".to_string(),
    }
}

/// A context whose `srpms.signature.key_file` names `key_name`, over the
/// source rpm fixture `source` of `anodizer_core::package_signature`.
#[cfg(unix)]
pub(super) fn srpm_fixture(source: &str, key_name: &str) -> Fixture {
    let mut f =
        Fixture::new(TestContextBuilder::new().crates(vec![app_crate("- formats: [deb]\n")]));
    f.ctx.config.srpms = Some(
        serde_yaml_ng::from_str(&format!(
            "enabled: true\nsignature: {{ key_file: \"{key_name}\" }}\n"
        ))
        .unwrap(),
    );
    f.add(source, "app-1.0.0-1.src.rpm", "src.rpm", "app", None);
    f
}

/// The runner's `gpg.conf` holds `armor`, which makes `--detach-sign` write
/// ASCII armor: the signature written into the source rpm is still one
/// binary packet by the named key, under the tag `rpm --addsign` uses for
/// the package's format version, in the space rpmbuild reserved for it.
#[cfg(unix)]
#[test]
fn an_armor_line_in_the_runners_gpg_conf_still_gives_a_binary_signature_by_the_named_key() {
    if !tools_present(&["gpg"]) {
        return;
    }
    let key = GpgTestKey::new("srpm@example.com", "");
    std::fs::write(key.home().join("gpg.conf"), "armor\n").unwrap();
    // The option file does what the review reproduced: a detached signature
    // made without --no-armor is armored.
    let probe = key.dir.path().join("probe");
    std::fs::write(&probe, "probe").unwrap();
    run_ok(
        Command::new("gpg")
            .env("GNUPGHOME", gpg_path(&key.home()))
            .args(["--batch", "--no-tty", "--yes", "--detach-sign", "--output"])
            .arg(gpg_path(&key.dir.path().join("probe.sig")))
            .arg(gpg_path(&probe)),
    );
    let armored = std::fs::read(key.dir.path().join("probe.sig")).unwrap();
    assert!(armored.starts_with(b"-----BEGIN PGP SIGNATURE-----"));

    let tools = gpg_with_gnupghome(key.dir.path(), &key.home());
    for (source, tag) in [
        ("rpmbuild-v4.src.rpm", sig::RPM_TAG_HEADER_RSA),
        ("rpmbuild-v6.src.rpm", sig::RPM_TAG_OPENPGP),
    ] {
        let mut f = srpm_fixture(source, "srpm@example.com");
        run_with(&mut f.ctx, &tools).unwrap();
        let bytes = f.bytes("app-1.0.0-1.src.rpm");
        let Some(EmbeddedSignature::Rpm {
            header: Some(header),
            header_and_payload: None,
        }) = sig::read(PackageFormat::Rpm, &bytes).unwrap()
        else {
            panic!("{source}: a header signature alone, as rpm --addsign writes");
        };
        assert_eq!(header.tag, tag, "{source}");
        assert_eq!(
            sig::sole_signature_issuers(&header.packet).unwrap(),
            std::slice::from_ref(&key.key_id),
            "{source}"
        );
        assert!(gpg_accepts(&key, PackageFormat::Rpm, &bytes), "{source}");
        // The signature takes its bytes from the reserved space.
        assert_eq!(bytes.len(), fixture(source).len(), "{source}");
        assert_eq!(
            sig::strip(PackageFormat::Rpm, &bytes).unwrap(),
            fixture(source)
        );
        if let Some(verdict) = key.rpm_accepts(&f.path("app-1.0.0-1.src.rpm")) {
            verdict.unwrap_or_else(|report| panic!("{source} rpm -Kv: {report}"));
        }
        assert_eq!(
            f.results(),
            [format!(
                "signed app-1.0.0-1.src.rpm (src.rpm, key {})",
                key.key_id
            )]
        );

        f.recapture();
        run_with(&mut f.ctx, &tools).unwrap();
        assert_eq!(
            f.results(),
            [format!(
                "app-1.0.0-1.src.rpm already carries key {}",
                key.key_id
            )]
        );
    }
}

/// A key name that matches two secret keys of the runner's keyring, and one
/// that starts with a dash, are refused before anything is signed.
#[cfg(unix)]
#[test]
fn a_key_name_matching_two_keys_or_starting_with_a_dash_is_refused() {
    if !tools_present(&["gpg"]) {
        return;
    }
    let key = GpgTestKey::new("one@team.example", "");
    run_ok(
        gpg_in_home(&key.home())
            .args(["--batch", "--no-tty", "--pinentry-mode", "loopback"])
            .args(["--passphrase", "", "--quick-gen-key", "two@team.example"])
            .args(["rsa2048", "sign", "never"]),
    );
    let tools = gpg_with_home(key.dir.path(), &key.home());
    let mut f = srpm_fixture("rpmbuild-v4.src.rpm", "team.example");
    assert_eq!(
        format!("{:#}", run_with(&mut f.ctx, &tools).unwrap_err()),
        "package-sign: srpms.signature.key_file (crate 'app') names 2 secret keys of the \
         runner's keyring; name the one key the source rpm is signed with by its fingerprint"
    );
    assert_eq!(
        f.bytes("app-1.0.0-1.src.rpm"),
        fixture("rpmbuild-v4.src.rpm")
    );

    let mut f = srpm_fixture("rpmbuild-v4.src.rpm", "--no-such-option");
    let error = format!("{:#}", run_with(&mut f.ctx, &tools).unwrap_err());
    assert!(
        error.starts_with(
            "package-sign: gpg finds no secret key for srpms.signature.key_file (crate 'app')"
        ),
        "{error}"
    );
    assert!(!error.contains("invalid option"), "{error}");
}

/// A source rpm key name spelled as the path of a package key file is read
/// as a name in the runner's keyring, never as the key imported from the
/// file.
#[cfg(unix)]
#[test]
fn a_source_rpm_key_name_equal_to_a_package_key_file_is_not_taken_for_that_file() {
    if !tools_present(&["gpg"]) {
        return;
    }
    let key = GpgTestKey::new("release@example.com", "");
    let empty = tempfile::tempdir().unwrap();
    let home = empty.path().join("home");
    std::fs::create_dir(&home).unwrap();
    let tools = gpg_with_gnupghome(empty.path(), &home);
    let config = format!(
        "- id: pkgs\n  formats: [deb]\n  deb: {{ signature: {{ key_file: \"{}\" }} }}\n",
        key.secret()
    );
    let mut f = Fixture::new(TestContextBuilder::new().crates(vec![app_crate(&config)]));
    f.ctx.config.srpms = Some(
        serde_yaml_ng::from_str(&format!(
            "enabled: true\nsignature: {{ key_file: \"{}\" }}\n",
            key.secret()
        ))
        .unwrap(),
    );
    f.add("signed.deb", "app.deb", "deb", "app", Some("pkgs"));
    f.add(
        "rpmbuild-v4.src.rpm",
        "app-1.0.0-1.src.rpm",
        "src.rpm",
        "app",
        None,
    );
    let error = format!("{:#}", run_with(&mut f.ctx, &tools).unwrap_err());
    assert!(
        error.starts_with(
            "package-sign: gpg finds no secret key for srpms.signature.key_file (crate 'app')"
        ),
        "{error}"
    );
    assert_eq!(
        issuer(PackageFormat::Deb, &f.bytes("app.deb")),
        std::slice::from_ref(&key.key_id)
    );
    assert_eq!(
        f.bytes("app-1.0.0-1.src.rpm"),
        fixture("rpmbuild-v4.src.rpm")
    );
    let _ = Command::new("gpgconf")
        .arg("--homedir")
        .arg(gpg_path(&home))
        .args(["--kill", "gpg-agent"])
        .output();
}

/// Every gpg run of an imported key reads no options file, speaks English
/// and puts `--` before the key file.
#[cfg(unix)]
#[test]
fn the_import_run_reads_no_options_file_untranslated_and_ends_its_options_before_the_file() {
    let stubs = tempfile::tempdir().unwrap();
    let stub = stubs.path().join("recording-gpg");
    let calls = stubs.path().join("calls");
    anodizer_core::test_helpers::fake_tool::write_executable_script(
        &stub,
        &format!(
            "#!/bin/sh\nprintf 'LC_ALL=%s %s\\n' \"$LC_ALL\" \"$*\" >> '{}'\n\
             echo 'gpg: no valid OpenPGP data found.' >&2\nexit 2\n",
            calls.display()
        ),
    );
    let key_file = stubs.path().join("release.asc");
    std::fs::write(&key_file, "not a key").unwrap();
    let config = format!(
        "- id: pkgs\n  formats: [deb]\n  deb: {{ signature: {{ key_file: \"{}\" }} }}\n",
        config_path(&key_file)
    );
    let mut f = Fixture::new(TestContextBuilder::new().crates(vec![app_crate(&config)]));
    f.add("signed.deb", "app.deb", "deb", "app", Some("pkgs"));
    let error = run_with(
        &mut f.ctx,
        &Tools {
            gpg: stub.display().to_string(),
            openssl: "openssl".to_string(),
        },
    )
    .unwrap_err();
    assert_eq!(
        format!("{error:#}"),
        "package-sign: gpg could not import nfpms[0].deb.signature.key_file (crate 'app'): gpg: \
         no valid OpenPGP data found."
    );
    let call = std::fs::read_to_string(&calls).unwrap();
    let words: Vec<&str> = call.split_whitespace().collect();
    assert_eq!(
        words[..3],
        ["LC_ALL=C", "--no-options", "--homedir"],
        "{call}"
    );
    assert_eq!(
        words[4..],
        [
            "--batch",
            "--no-tty",
            "--import",
            "--",
            key_file.to_str().unwrap()
        ],
        "{call}"
    );
}

/// The time a signature carries is the source date, else the commit's
/// time, else the signing key's creation time when that is later; `key_id`
/// picks the key or subkey that signs.
#[test]
fn the_signature_carries_the_source_date_and_is_made_by_the_key_the_key_id_picks() {
    if !tools_present(&["gpg"]) {
        return;
    }
    let key = GpgTestKey::new("release@example.com", "");
    let subkey = key.add_signing_subkey();
    assert_ne!(subkey, key.key_id);
    let listing = String::from_utf8(run_ok(gpg_in_home(&key.home()).args([
        "--batch",
        "--with-colons",
        "--list-secret-keys",
    ])))
    .unwrap();
    let keys = gpg::parse_secret_keys(&listing);
    let created = |id: &str| keys.keys.iter().find(|k| k.id == id).unwrap().created;

    let sign = |key_id: Option<&str>, epoch: Option<&str>, commit: Option<&str>| {
        let config = format!(
            "- id: pkgs\n  formats: [deb]\n  deb: {{ signature: {{ key_file: \"{}\"{} }} }}\n",
            key.secret(),
            key_id
                .map(|id| format!(", key_id: \"{id}\""))
                .unwrap_or_default()
        );
        let mut builder = TestContextBuilder::new().crates(vec![app_crate(&config)]);
        if let Some(epoch) = epoch {
            builder = builder.env("SOURCE_DATE_EPOCH", epoch);
        }
        let mut f = Fixture::new(builder);
        if let Some(commit) = commit {
            f.ctx.template_vars_mut().set("CommitTimestamp", commit);
        }
        f.add("signed.deb", "app.deb", "deb", "app", Some("pkgs"));
        f.run().unwrap();
        let bytes = f.bytes("app.deb");
        let Some(EmbeddedSignature::Deb { armored, .. }) =
            sig::read(PackageFormat::Deb, &bytes).unwrap()
        else {
            panic!("no signature");
        };
        (
            issuer(PackageFormat::Deb, &bytes),
            key.signature_times(&armored),
        )
    };

    // Without a key_id gpg signs with the newest signing subkey.
    assert_eq!(
        sign(None, Some("4000000000"), None),
        (vec![subkey.clone()], vec![4_000_000_000])
    );
    // The commit's time stands in for an unset source date.
    assert_eq!(
        sign(None, None, Some("4100000000")),
        (vec![subkey.clone()], vec![4_100_000_000])
    );
    assert_eq!(
        sign(None, Some("4000000000"), Some("4100000000")).1,
        [4_000_000_000],
        "the source date comes first"
    );
    // A key_id picks the primary key, and a source date before that key
    // was made gives the key's own creation time.
    assert_eq!(
        sign(Some(&key.key_id), Some("1600000000"), None),
        (vec![key.key_id.clone()], vec![created(&key.key_id)])
    );
    assert_eq!(
        sign(Some(&subkey), Some("1600000000"), None),
        (vec![subkey.clone()], vec![created(&subkey)])
    );
}

/// The record is written before the package. A run ended between the two
/// leaves a record naming a package the dist still holds as preserved; the
/// next run signs it and keeps the digest recorded for it. A temporary file
/// an ended write left beside the package or the record is removed.
#[test]
fn a_run_ended_between_the_record_and_the_package_is_finished_by_the_next_run() {
    if !tools_present(&["gpg", "openssl"]) {
        return;
    }
    let gpg_key = GpgTestKey::new("release@example.com", "");
    let apk_key = ApkTestKey::new(None);
    let config = signing_config(&gpg_key.secret(), &apk_key.private());
    let mut f = Fixture::new(TestContextBuilder::new().crates(vec![app_crate(&config)]));
    f.add("signed.deb", "app.deb", "deb", "app", Some("pkgs"));
    f.ctx.artifacts.all_mut()[0].size = Some(1);
    let record_path = EmbeddedSignatureRecord::path(f.dist.path());
    std::fs::write(
        &record_path,
        serde_json::json!({
            "version": 1,
            "packages": [{
                "path": "linux/app.deb",
                "format": "deb",
                "preserved_sha256": "sha256:recorded-by-the-ended-run",
                "unsigned_sha256": "sha256:unsigned",
                "action": "resigned",
                "key": gpg_key.key_id,
            }],
        })
        .to_string(),
    )
    .unwrap();
    let linux = f.dist.path().join("linux");
    let leftovers = [
        linux.join("app.deb.4242.1700000000000000000.tmp"),
        f.dist.path().join("embedded-signatures.json.4242.17.tmp"),
    ];
    let kept = [
        linux.join("app.deb.notes.tmp"),
        linux.join("app.deb.4242.tmp"),
    ];
    for path in leftovers.iter().chain(&kept) {
        std::fs::write(path, "half a write").unwrap();
    }

    f.run().unwrap();

    let bytes = f.bytes("app.deb");
    assert_eq!(
        issuer(PackageFormat::Deb, &bytes),
        std::slice::from_ref(&gpg_key.key_id)
    );
    assert!(gpg_accepts(&gpg_key, PackageFormat::Deb, &bytes));
    let entry = &f.record()["packages"][0];
    assert_eq!(
        entry["preserved_sha256"],
        "sha256:recorded-by-the-ended-run"
    );
    assert_eq!(
        entry["unsigned_sha256"],
        format!(
            "sha256:{}",
            sig::unsigned_sha256(PackageFormat::Deb, &fixture("signed.deb")).unwrap()
        )
    );
    assert_eq!(f.record()["packages"].as_array().unwrap().len(), 1);
    // The artifact's size is the rewritten file's.
    assert_ne!(bytes.len(), fixture("signed.deb").len());
    assert_eq!(
        f.artifact("app.deb").size,
        Some(u64::try_from(bytes.len()).unwrap())
    );
    for path in &leftovers {
        assert!(!path.exists(), "{} was left", path.display());
    }
    for path in &kept {
        assert!(path.exists(), "{} is no interrupted write", path.display());
    }
}

/// The record names a package by its path below the dist root the run
/// reads, the per-crate `dist/<crate>/` included, and a package outside
/// that root is refused.
#[test]
fn the_record_of_a_per_crate_dist_names_the_package_below_that_dist() {
    let config = signing_config("/keys/release.asc", "/keys/apk.pem");
    let root = tempfile::tempdir().unwrap();
    let dist = root.path().join("dist").join("app");
    let package = |ctx: &mut Context, path: PathBuf| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, fixture("signed.deb")).unwrap();
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::LinuxPackage,
            name: String::new(),
            path,
            target: None,
            crate_name: "app".to_string(),
            metadata: std::collections::HashMap::from([
                ("format".to_string(), "deb".to_string()),
                ("id".to_string(), "pkgs".to_string()),
            ]),
            size: None,
        });
    };
    let context = || {
        TestContextBuilder::new()
            .tag("v1.0.0")
            .crates(vec![app_crate(&config)])
            .skip_stages(vec!["sign".to_string()])
            .dist(dist.clone())
            .build()
    };

    let mut ctx = context();
    package(&mut ctx, dist.join("linux").join("app.deb"));
    run_with(&mut ctx, &Tools::default()).unwrap();
    let record = EmbeddedSignatureRecord::read(&dist).unwrap().unwrap();
    assert_eq!(
        record
            .packages
            .iter()
            .map(|p| p.path.as_str())
            .collect::<Vec<_>>(),
        ["linux/app.deb"]
    );
    assert!(!EmbeddedSignatureRecord::path(&root.path().join("dist")).exists());

    // A sibling crate's package is outside this run's dist.
    let mut ctx = context();
    let outside = root.path().join("dist").join("core").join("core.deb");
    package(&mut ctx, outside.clone());
    let error = format!("{:#}", run_with(&mut ctx, &Tools::default()).unwrap_err());
    // Both paths in the one spelling, whatever separator each was stored with.
    let shown = |path: &Path| {
        anodizer_core::path_util::slash_display(Path::new(&anodizer_core::path_util::display_path(
            path,
        )))
    };
    assert!(!cfg!(windows) || !error.contains('\\'), "{error}");
    assert_eq!(
        error,
        format!(
            "package-sign: core.deb is at {}, outside the dist directory {}, so the record of \
             embedded signatures cannot name it",
            shown(&outside),
            shown(&dist)
        )
    );
    assert_eq!(std::fs::read(&outside).unwrap(), fixture("signed.deb"));
}

/// An error from reading a package names the stage, the package, its
/// signature block and its crate; an apk key name too long for a tar entry
/// names the config key that sets it.
#[test]
fn a_package_that_cannot_be_read_and_a_key_name_too_long_name_the_package_and_its_config() {
    let config = signing_config("/keys/release.asc", "/keys/apk.pem");
    let mut f = Fixture::new(
        TestContextBuilder::new()
            .crates(vec![app_crate(&config)])
            .skip_stages(vec!["sign".to_string()]),
    );
    f.add("signed.rpm", "app.rpm", "rpm", "app", Some("pkgs"));
    let cut = &fixture("signed.rpm")[..120];
    std::fs::write(f.path("app.rpm"), cut).unwrap();
    assert_eq!(
        format!("{:#}", f.run().unwrap_err()),
        "package-sign: app.rpm (nfpms[0].rpm.signature, crate 'app'): rpm: no whole signature \
         header after the lead"
    );

    if !tools_present(&["openssl"]) {
        return;
    }
    let apk_key = ApkTestKey::new(None);
    let name = "k".repeat(83);
    let config = format!(
        "- id: pkgs\n  formats: [apk]\n  apk: {{ signature: {{ key_file: \"{}\", key_name: {name} }} }}\n",
        apk_key.private()
    );
    let mut f = Fixture::new(TestContextBuilder::new().crates(vec![app_crate(&config)]));
    f.add("signed.apk", "app.apk", "apk", "app", Some("pkgs"));
    assert_eq!(
        format!("{:#}", f.run().unwrap_err()),
        format!(
            "package-sign: nfpms[0].apk.signature.key_name (crate 'app') gives app.apk the \
             signature entry name '.SIGN.RSA.{name}.rsa.pub', which is 101 bytes long; a tar \
             entry name holds at most 100, so set a shorter key_name"
        )
    );
    assert_eq!(f.bytes("app.apk"), fixture("signed.apk"));
}

/// A package whose signature names no key is said to carry one that names
/// no key, with no empty key id in the line.
#[test]
fn a_signature_that_names_no_key_is_worded_without_an_empty_key() {
    let config = signing_config("{{ .Env.GPG_KEY_PATH }}", "{{ .Env.APK_KEY_PATH }}");
    let mut f = Fixture::new(TestContextBuilder::new().crates(vec![app_crate(&config)]));
    f.ctx.template_vars_mut().set_env("GPG_KEY_PATH", "");
    f.add("signed.deb", "app.deb", "deb", "app", Some("pkgs"));
    let nameless = sig::replace(
        PackageFormat::Deb,
        &fixture("signed.deb"),
        &EmbeddedSignature::Deb {
            member: sig::deb_member_name("origin").unwrap(),
            armored: sig::armor_signature(b"not a packet").into_bytes(),
        },
    )
    .unwrap();
    std::fs::write(f.path("app.deb"), &nameless).unwrap();
    assert_eq!(
        format!("{:#}", f.run().unwrap_err()),
        "package-sign: nfpms[0].deb.signature.key_file (crate 'app') renders blank; app.deb \
         carries a signature that names no key, so it cannot be taken for the release key's. \
         Set GPG_KEY_PATH on the publish runner, or pass --skip=sign to publish the packages \
         unsigned."
    );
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

/// Signature content beside the key's own good signature is outside the
/// unsigned digest, so the package is signed again and written without it.
#[test]
fn a_signature_slot_holding_more_than_the_keys_signature_is_signed_again() {
    if !tools_present(&["gpg", "openssl"]) {
        return;
    }
    let gpg_key = GpgTestKey::new("release@example.com", "");
    let apk_key = ApkTestKey::new(None);
    let config = signing_config(&gpg_key.secret(), &apk_key.private());
    let mut f = Fixture::new(TestContextBuilder::new().crates(vec![app_crate(&config)]));
    f.add_all("signed");
    f.run().unwrap();
    let signed: Vec<Vec<u8>> = ["app.deb", "app.rpm", "app.apk"]
        .iter()
        .map(|n| f.bytes(n))
        .collect();

    // Each package keeps the key's signature where the stage reads it and
    // gains junk beside it: a second `_gpg*` member, a tag 267 beside tag
    // 268, a second tar entry in the signature member.
    let edited = [
        sig::deb_with_member(&signed[0], "_gpgmaint", b"junk").unwrap(),
        sig::rpm_with_signature_tag(&signed[1], sig::RPM_TAG_HEADER_DSA, b"junk").unwrap(),
        sig::apk_with_second_signature_entry(&signed[2], ".SIGN.RSA.other.rsa.pub", b"junk")
            .unwrap(),
    ];
    let packages = [
        ("app.deb", PackageFormat::Deb, gpg_key.key_id.as_str()),
        ("app.rpm", PackageFormat::Rpm, gpg_key.key_id.as_str()),
        ("app.apk", PackageFormat::Apk, "release.rsa.pub"),
    ];
    for ((name, format, _), (edited, signed)) in packages.iter().zip(edited.iter().zip(&signed)) {
        assert_ne!(edited, signed, "{name}");
        assert_eq!(
            sig::read(*format, edited).unwrap(),
            sig::read(*format, signed).unwrap(),
            "{name}: the key's signature is still the one read"
        );
        assert_eq!(
            sig::unsigned_sha256(*format, edited).unwrap(),
            sig::unsigned_sha256(*format, signed).unwrap(),
            "{name}: the junk is outside the unsigned digest"
        );
        std::fs::write(f.path(name), edited).unwrap();
    }
    // What a publish command asks before it uploads names all three.
    assert_eq!(
        awaiting_with(&mut f.ctx, &Tools::default()).unwrap(),
        ["app.deb", "app.rpm", "app.apk"]
    );

    f.recapture();
    f.run().unwrap();
    for ((name, format, key), signed) in packages.iter().zip(&signed) {
        let line = format!("re-signed {name} ({format}, key {key})");
        assert!(f.results().contains(&line), "{line}: {:?}", f.results());
        let bytes = f.bytes(name);
        // An RSA signature at the same time is the same bytes, so the
        // package is the one the first run wrote, junk gone.
        assert!(
            &bytes == signed,
            "{name} still differs from the signed package"
        );
        let carried = sig::read(*format, &bytes).unwrap().unwrap();
        assert!(
            sig::replace(*format, &bytes, &carried).unwrap() == bytes,
            "{name} holds more than its signature"
        );
        let verifies = match format {
            PackageFormat::Apk => apk_key.openssl_verifies(&bytes),
            _ => gpg_accepts(&gpg_key, *format, &bytes),
        };
        assert!(verifies, "{name}");
    }
    assert!(
        !f.results().iter().any(|l| l.contains("already carries")),
        "{:?}",
        f.results()
    );
    if let Some(verdict) = gpg_key.rpm_accepts(&f.path("app.rpm")) {
        verdict.unwrap_or_else(|report| panic!("rpm -Kv: {report}"));
    }
}

#[test]
fn the_rpm_check_asks_for_a_signature_verdict_by_the_key() {
    let key = "756E1671132663A9";
    for (report, want) in [
        // rpm 6 and rpm 4, signed by the key.
        (
            "app.rpm:\n    Header OpenPGP V4 RSA/SHA256 signature, key ID 756e1671132663a9: OK\n    Header SHA256 digest: OK\n    Legacy OpenPGP V4 RSA/SHA256 signature, key ID 756e1671132663a9: OK\n",
            true,
        ),
        (
            "app.rpm:\n    Header V4 RSA/SHA256 Signature, key ID 132663a9: OK\n    Header SHA256 digest: OK\n",
            true,
        ),
        (
            "app.rpm:\n    Header OpenPGP V4 RSA/SHA256 signature, key fingerprint: 6a48c421c88bc8f5687a3c2d756e1671132663a9: OK\n",
            true,
        ),
        // Digests alone, which rpm prints for an unsigned package.
        (
            "app.rpm:\n    Header SHA256 digest: OK\n    Payload SHA256 digest: OK\n",
            false,
        ),
        ("app.rpm: digests OK\n", false),
        (
            "app.rpm:\n    Header V4 RSA/SHA256 Signature, key ID 132663a9: NOKEY\n    Header SHA256 digest: OK\n",
            false,
        ),
        (
            "app.rpm:\n    Header V4 RSA/SHA256 Signature, key ID 132663a9: OK\n    V4 RSA/SHA256 Signature, key ID 132663a9: BAD\n",
            false,
        ),
        // A good signature by another key.
        (
            "app.rpm:\n    Header V4 RSA/SHA256 Signature, key ID 0badc0de: OK\n",
            false,
        ),
    ] {
        assert_eq!(rpm_signature_verdict(report, key), want, "{report}");
    }
}

#[test]
fn a_package_no_nfpm_entry_builds_is_named_at_verbose_and_left() {
    let config = r#"
- id: pkgs
  formats: [deb]
  deb: { signature: { key_file: "{{ .Env.NO_SUCH_KEY }}" } }
- id: plain
  formats: [rpm]
"#;
    let mut f = Fixture::new(TestContextBuilder::new().crates(vec![app_crate(config)]));
    // No entry has this id; the rpm's entry has no signature block.
    f.add("signed.deb", "stray.deb", "deb", "app", Some("other"));
    f.add("signed.deb", "idless.deb", "deb", "app", None);
    f.add("signed.rpm", "app.rpm", "rpm", "app", Some("plain"));
    f.run().unwrap();
    assert_eq!(f.bytes("stray.deb"), fixture("signed.deb"));
    assert_eq!(
        f.lines(),
        [
            "left stray.deb as built — crate 'app' has no nfpms entry with id 'other' and format deb",
            "left idless.deb as built — crate 'app' has no nfpms entry with no id and format deb",
        ]
    );
    assert!(f.results().is_empty(), "the lines are verbose ones");
    assert!(
        awaiting_with(&mut f.ctx, &Tools::default())
            .unwrap()
            .is_empty()
    );
}

/// What `packages_awaiting_package_sign` names, through the stage's own
/// decision for each package.
#[test]
fn the_packages_a_publish_run_has_still_to_sign_are_named_until_it_has_run() {
    if !tools_present(&["gpg", "openssl"]) {
        return;
    }
    let gpg_key = GpgTestKey::new("release@example.com", "");
    let apk_key = ApkTestKey::new(None);
    let all = ["app.deb", "app.rpm", "app.apk"];
    let awaiting = |f: &mut Fixture| awaiting_with(&mut f.ctx, &Tools::default()).unwrap();
    let with_key = signing_config(&gpg_key.secret(), &apk_key.private());
    let without_key = signing_config("{{ .Env.NO_SUCH_KEY }}", "{{ .Env.NO_SUCH_KEY }}");
    let blank_key = signing_config("{{ .Env.BLANK_KEY }}", "{{ .Env.BLANK_KEY }}");
    let builder = |config: &str| TestContextBuilder::new().crates(vec![app_crate(config)]);
    // The context of another command over the dist `f` holds.
    let reopened = |f: Fixture, builder: TestContextBuilder| {
        let mut g = Fixture::over(f.dist, builder);
        for ext in ["deb", "rpm", "apk"] {
            g.register(&format!("app.{ext}"), ext, "app", Some("pkgs"));
        }
        g
    };

    // A preserved dist: every package carries the build's key. The question
    // signs nothing, writes nothing and prints nothing.
    let mut f = Fixture::new(builder(&with_key));
    f.add_all("signed");
    assert_eq!(awaiting(&mut f), all);
    assert!(f.results().is_empty(), "{:?}", f.results());
    for ext in ["deb", "rpm", "apk"] {
        assert_eq!(
            f.bytes(&format!("app.{ext}")),
            fixture(&format!("signed.{ext}"))
        );
    }
    assert!(!EmbeddedSignatureRecord::path(f.dist.path()).exists());
    assert!(
        !f.artifact("app.deb")
            .metadata
            .contains_key(EMBEDDED_SIGNATURE_KEY_META)
    );
    // A runner without the key, where the stage would fail: still all.
    let mut f = reopened(f, builder(&without_key));
    assert_eq!(awaiting(&mut f), all);
    // Deselecting every publisher that uploads a package asks for nothing.
    let mut f = reopened(
        f,
        builder(&with_key).publisher_allowlist(vec!["cargo".to_string()]),
    );
    assert!(awaiting(&mut f).is_empty());

    // After the stage ran: none, on the runner that holds the key and, by
    // the record, on one that does not.
    let mut f = reopened(f, builder(&with_key));
    f.run().unwrap();
    assert!(awaiting(&mut f).is_empty());
    let mut f = reopened(f, builder(&without_key));
    assert!(awaiting(&mut f).is_empty(), "the record vouches for each");
    assert!(f.results().is_empty(), "{:?}", f.results());
    // A package altered since the record was written is awaiting again.
    let signed_deb = f.bytes("app.deb");
    std::fs::write(f.path("app.deb"), fixture("signed.deb")).unwrap();
    assert_eq!(awaiting(&mut f), ["app.deb"], "another key than recorded");
    std::fs::write(f.path("app.deb"), &signed_deb).unwrap();
    // Without its record the same dist is one this runner cannot vouch for.
    std::fs::remove_file(EmbeddedSignatureRecord::path(f.dist.path())).unwrap();
    assert_eq!(awaiting(&mut f), all);

    // Under --skip=sign the signed packages await their strip; after it,
    // none does, with or without the flag's record.
    let skip_sign = |config: &str| builder(config).skip_stages(vec!["sign".to_string()]);
    let mut f = Fixture::new(skip_sign(&without_key));
    f.add_all("signed");
    assert_eq!(awaiting(&mut f), all);
    f.run().unwrap();
    assert!(awaiting(&mut f).is_empty());
    // The stripped dist read without --skip=sign on a runner that holds
    // the key: the stage would sign, and the record says a run stripped.
    let mut f = reopened(f, builder(&with_key));
    assert!(awaiting(&mut f).is_empty());

    // Unsigned packages under a key that renders blank, and packages under
    // no signature block, are left by the stage.
    let mut f = Fixture::new(builder(&blank_key));
    f.ctx.template_vars_mut().set_env("BLANK_KEY", "");
    f.add_all("unsigned");
    assert!(awaiting(&mut f).is_empty());
    let mut f = Fixture::new(builder("- id: pkgs\n  formats: [deb, rpm, apk]\n"));
    f.add_all("signed");
    assert!(awaiting(&mut f).is_empty());
    // A package the build left unsigned, for a key this machine renders:
    // the publish run signs it, so it is named too.
    let mut f = Fixture::new(builder(&with_key));
    f.add_all("unsigned");
    assert_eq!(awaiting(&mut f), all);
}

/// A run ended after it wrote the record and before it wrote the package
/// leaves a record naming a key the package does not carry.
#[test]
fn a_package_the_record_names_and_no_run_reached_still_awaits_its_signature() {
    let config = signing_config("{{ .Env.NO_SUCH_KEY }}", "{{ .Env.NO_SUCH_KEY }}");
    let mut f = Fixture::new(TestContextBuilder::new().crates(vec![app_crate(&config)]));
    f.add("signed.deb", "app.deb", "deb", "app", Some("pkgs"));
    let preserved = fixture("signed.deb");
    let unsigned = sig::unsigned_sha256(PackageFormat::Deb, &preserved).unwrap();
    let record_path = EmbeddedSignatureRecord::path(f.dist.path());
    let record = |action: &str, key: &str| {
        std::fs::write(
            &record_path,
            format!(
                r#"{{"version":1,"packages":[{{"path":"linux/app.deb","format":"deb","preserved_sha256":"sha256:{}","unsigned_sha256":"sha256:{unsigned}","action":"{action}"{key}}}]}}"#,
                sig::package_sha256(&preserved)
            ),
        )
        .unwrap();
    };
    let awaiting = |f: &mut Fixture| awaiting_with(&mut f.ctx, &Tools::default()).unwrap();

    record("resigned", r#","key":"0123456789ABCDEF""#);
    assert_eq!(
        awaiting(&mut f),
        ["app.deb"],
        "the package carries the build's key"
    );
    record("stripped", "");
    assert_eq!(awaiting(&mut f), ["app.deb"], "the package is still signed");
    // The record of what the package is: the key it carries.
    record("resigned", &format!(r#","key":"{FIXTURE_KEY_ID}""#));
    assert!(awaiting(&mut f).is_empty());
}

#[test]
fn a_signing_time_at_the_clocks_second_is_waited_out_before_gpg_is_asked() {
    use std::cell::Cell;
    // The clock moves one second for every five sleeps.
    let waited = |time: i64, start: i64| {
        let sleeps = Cell::new(0i64);
        gpg::wait_out_the_second(
            time,
            || start + sleeps.get() / 5,
            |_| sleeps.set(sleeps.get() + 1),
        );
        (sleeps.get(), start + sleeps.get() / 5)
    };
    let (sleeps, clock) = waited(1_000, 1_000);
    assert!(sleeps > 0 && clock == 1_001, "the current second is left");
    let (sleeps, clock) = waited(1_002, 1_000);
    assert!(
        sleeps > 0 && clock == 1_003,
        "a second about to come is left"
    );
    assert_eq!(waited(999, 1_000), (0, 1_000), "a past time needs no wait");
    assert_eq!(waited(5_000, 1_000), (0, 1_000), "a far time needs no wait");
}

/// gpg, the signer on this host, runs under a faked time handed as
/// `--faked-system-time=<time>!` and prints `faked system time` when it
/// holds one; what `sign_at` returns.
fn gpg_holds_the_faked_time(key: &GpgTestKey, time: u64) -> bool {
    let message = key.dir.path().join("m");
    std::fs::write(&message, b"m").unwrap();
    let output = gpg_in_home(&key.home())
        .args(["--batch", "--no-tty", "--yes"])
        .arg(format!("--faked-system-time={time}!"))
        .args(["--no-armor", "--detach-sign", "--output"])
        .arg(gpg_path(&key.dir.path().join("s")))
        .arg(gpg_path(&message))
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stderr).contains("faked system time")
}

fn clock_second() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// The signing time of a package is a time in the past (the source date or
/// the commit time), and gpg holds such a time as its faked time.
#[test]
fn gpg_holds_a_past_signing_time_as_its_faked_time() {
    if !tools_present(&["gpg"]) {
        return;
    }
    let key = GpgTestKey::new("clock@example.com", "");
    assert!(gpg_holds_the_faked_time(&key, clock_second() - 5));
}

/// GnuPG 2.4.8 reads a faked time equal to its clock's current second as no
/// faked time. No behaviour of anodizer depends on a GnuPG release keeping
/// that: `wait_out_the_second` waits either way.
#[test]
#[ignore = "evidence for gpg.rs wait_out_the_second, observed on GnuPG 2.4.8; another GnuPG release may differ with no defect in anodizer"]
fn gpg_dates_a_signature_by_its_clock_when_asked_for_the_clocks_own_second() {
    if !tools_present(&["gpg"]) {
        return;
    }
    let key = GpgTestKey::new("clock@example.com", "");
    let ignored = (0..5).any(|_| !gpg_holds_the_faked_time(&key, clock_second()));
    assert!(ignored, "gpg held its own current second as a faked time");
}
