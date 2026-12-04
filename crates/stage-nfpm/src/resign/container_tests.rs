//! Whether the package managers accept a package the stage signed again:
//! `apk` on Alpine, `rpm` 6 on Fedora, `rpm` 4 on an EL 9 image, and `gpg`
//! and `dpkg` on Debian, each in a container that holds only the test's own
//! public keys.
//!
//! Every test here is ignored in a plain run, since it needs a docker
//! daemon and pulls images; `task test:package-acceptance` runs them.
#![cfg(unix)]

use std::path::Path;
use std::process::Command;

use anodizer_core::test_helpers::TestContextBuilder;
use anodizer_core::test_helpers::package_signing::tools_present;

use super::run_with;
use super::tests::{
    ApkTestKey, Fixture, GpgTestKey, app_crate, gpg_with_home, rpm_signature_verdict,
    signing_config, srpm_fixture,
};

const ALPINE: &str = "alpine:3.22";
/// A Fedora release whose `rpm` is version 6.
const FEDORA: &str = "fedora:43";
/// An EL 9 image, whose `rpm` is version 4.
const EL9: &str = "almalinux:9";
const DEBIAN: &str = "debian:trixie-slim";

/// The name every package fixture carries.
const PACKAGE: &str = "fixture";

/// The gpg keys the packages are signed with: the directory each key's
/// packages are staged under, and the algorithm `gpg --quick-gen-key` takes.
const GPG_KEYS: [(&str, &str); 2] = [("rsa", "rsa2048"), ("ed25519", "ed25519")];

/// The packages the stage signed again and the public keys that verify
/// them, laid out for a container to mount:
///
/// ```text
/// release.rsa.pub                 the apk key, named as the apk's signature member names it
/// rsa/public.asc                  the RSA gpg key
/// rsa/app.deb  app.rpm  app.apk   the nfpm fixtures, signed again
/// rsa/v4.src.rpm  v6.src.rpm      the rpmbuild source rpms, signed again
/// ed25519/…                       the same under an Ed25519 gpg key
/// ```
struct Staged {
    dir: tempfile::TempDir,
    keys: Vec<(&'static str, GpgTestKey)>,
}

impl Staged {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let apk_key = ApkTestKey::new(None);
        std::fs::copy(
            apk_key.dir.path().join("apk.pub"),
            dir.path().join("release.rsa.pub"),
        )
        .unwrap();
        let mut keys = Vec::new();
        for (label, algorithm) in GPG_KEYS {
            let email = format!("{label}@example.com");
            let key = GpgTestKey::of_algorithm(&email, "", algorithm);
            let out = dir.path().join(label);
            std::fs::create_dir(&out).unwrap();
            std::fs::copy(key.public(), out.join("public.asc")).unwrap();

            let mut f = Fixture::new(TestContextBuilder::new().crates(vec![app_crate(
                &signing_config(&key.secret(), &apk_key.private()),
            )]));
            f.add_all("signed");
            f.run().unwrap();
            for ext in ["deb", "rpm", "apk"] {
                let name = format!("app.{ext}");
                std::fs::copy(f.path(&name), out.join(&name)).unwrap();
            }

            let tools = gpg_with_home(key.dir.path(), &key.home());
            for version in ["v4", "v6"] {
                let mut f = srpm_fixture(&format!("rpmbuild-{version}.rsa.src.rpm"), &email);
                run_with(&mut f.ctx, &tools).unwrap();
                std::fs::copy(
                    f.path("app-1.0.0-1.src.rpm"),
                    out.join(format!("{version}.src.rpm")),
                )
                .unwrap();
            }
            keys.push((label, key));
        }
        Self { dir, keys }
    }
}

fn docker(args: &[&str]) -> (bool, String) {
    let output = Command::new("docker").args(args).output().expect("docker");
    (
        output.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ),
    )
}

/// A running container with the staged directory mounted read-only at
/// `/in`, removed when dropped.
struct Container {
    image: &'static str,
    id: String,
}

impl Container {
    fn start(image: &'static str, staged: &Path) -> Self {
        let mount = format!("{}:/in:ro", staged.display());
        let output = Command::new("docker")
            .args(["run", "--detach", "--rm", "--volume", &mount, image])
            .args(["sleep", "1800"])
            .output()
            .expect("docker");
        assert!(
            output.status.success(),
            "docker run {image}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let id = String::from_utf8(output.stdout).unwrap().trim().to_string();
        let (_, digest) = docker(&[
            "image",
            "inspect",
            "--format",
            "{{join .RepoDigests \" \"}}",
            image,
        ]);
        println!("[{image}] image {}", digest.trim());
        Self { image, id }
    }

    /// Run `script` through the container's `sh`, print it and what it
    /// wrote, and return whether it succeeded with its output.
    fn run(&self, script: &str) -> (bool, String) {
        let (ok, output) = docker(&["exec", &self.id, "sh", "-c", script]);
        println!("[{}] $ {script}", self.image);
        for line in output.lines() {
            println!("[{}]   {line}", self.image);
        }
        println!(
            "[{}]   exit: {}",
            self.image,
            if ok { "0" } else { "failed" }
        );
        (ok, output)
    }

    /// The output of `script`, which must succeed.
    fn accepts(&self, script: &str) -> String {
        let (ok, output) = self.run(script);
        assert!(ok, "{}: `{script}` failed:\n{output}", self.image);
        output
    }

    /// The output of `script`, which must fail.
    fn refuses(&self, script: &str) -> String {
        let (ok, output) = self.run(script);
        assert!(!ok, "{}: `{script}` passed:\n{output}", self.image);
        output
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        let _ = docker(&["rm", "--force", &self.id]);
    }
}

fn needs() -> bool {
    tools_present(&["docker", "gpg", "openssl"])
}

/// `rpm` of major version `major` in `image` reports a good signature by
/// the test's key on each of `files` once the key is imported and none
/// before, and installs the binary rpm with its signature checked.
fn rpm_accepts_the_packages(image: &'static str, major: u32, files: &[&str]) {
    if !needs() {
        return;
    }
    let staged = Staged::new();
    let c = Container::start(image, staged.dir.path());
    let version = c.accepts("rpm --version");
    assert!(
        version.contains(&format!("version {major}.")),
        "{image} holds {version}"
    );
    for (label, key) in &staged.keys {
        let (_, unknown) = c.run(&format!("rpm -Kv /in/{label}/app.rpm"));
        assert!(
            !rpm_signature_verdict(&unknown, &key.key_id),
            "{image} passed {label}/app.rpm before its key was imported:\n{unknown}"
        );
        c.accepts(&format!("rpm --import /in/{label}/public.asc"));
        for file in files {
            let report = c.accepts(&format!("rpm -Kv /in/{label}/{file}"));
            assert!(
                rpm_signature_verdict(&report, &key.key_id),
                "{image}: no good signature by {} on {label}/{file}:\n{report}",
                key.key_id
            );
        }
        // The second key's package is the same name and version, so it is
        // installed over the first.
        c.accepts(&format!(
            "rpm -i --nodeps --replacepkgs /in/{label}/app.rpm"
        ));
        let installed = c.accepts(&format!("rpm -q {PACKAGE}"));
        assert!(installed.starts_with(PACKAGE), "{installed}");
    }
}

#[test]
#[ignore = "needs docker; run through `task test:package-acceptance`"]
fn rpm_6_accepts_a_binary_rpm_and_a_v4_and_v6_source_rpm_signed_again() {
    rpm_accepts_the_packages(FEDORA, 6, &["app.rpm", "v4.src.rpm", "v6.src.rpm"]);
}

#[test]
#[ignore = "needs docker; run through `task test:package-acceptance`"]
fn rpm_4_accepts_a_binary_rpm_and_a_v4_source_rpm_signed_again() {
    rpm_accepts_the_packages(EL9, 4, &["app.rpm", "v4.src.rpm"]);
}

#[test]
#[ignore = "needs docker; run through `task test:package-acceptance`"]
fn apk_verifies_and_installs_an_apk_signed_again_once_its_key_is_trusted() {
    if !needs() {
        return;
    }
    let staged = Staged::new();
    let c = Container::start(ALPINE, staged.dir.path());
    c.accepts("apk --version");
    let untrusted = c.refuses("apk verify /in/rsa/app.apk");
    assert!(untrusted.contains("UNTRUSTED"), "{untrusted}");
    c.refuses("apk add --no-network /in/rsa/app.apk");

    c.accepts("cp /in/release.rsa.pub /etc/apk/keys/release.rsa.pub");
    let verified = c.accepts("apk verify /in/rsa/app.apk");
    assert!(verified.contains("/in/rsa/app.apk: 0 - OK"), "{verified}");
    let added = c.accepts("apk add --no-network /in/rsa/app.apk");
    assert!(added.contains(&format!("Installing {PACKAGE} ")), "{added}");
    c.accepts(&format!("apk info -e {PACKAGE}"));
}

#[test]
#[ignore = "needs docker; run through `task test:package-acceptance`"]
fn gpg_verifies_the_signature_member_of_a_deb_signed_again_and_dpkg_installs_it() {
    if !needs() {
        return;
    }
    let staged = Staged::new();
    let c = Container::start(DEBIAN, staged.dir.path());
    c.accepts(
        "apt-get update -qq && \
         apt-get install -y -qq --no-install-recommends gnupg binutils >/dev/null && \
         gpg --version | head -n 1",
    );
    // The signature is over the three members in this order, concatenated.
    let verify = "cat debian-binary control.tar.* data.tar.* | \
                  gpg --batch --verify _gpgorigin -";
    for (label, key) in &staged.keys {
        let members = c.accepts(&format!(
            "mkdir -p /w/{label} && cd /w/{label} && ar x /in/{label}/app.deb && ls -A"
        ));
        assert!(members.contains("_gpgorigin"), "{members}");
        let unknown = c.refuses(&format!("cd /w/{label} && {verify}"));
        assert!(!unknown.contains("Good signature"), "{unknown}");
        c.accepts(&format!("gpg --batch --import /in/{label}/public.asc"));
        let verdict = c.accepts(&format!("cd /w/{label} && {verify}"));
        assert!(
            verdict.contains("Good signature from") && verdict.contains(&key.key_id),
            "no good signature by {} on {label}/app.deb:\n{verdict}",
            key.key_id
        );
        c.accepts(&format!("dpkg -i /in/{label}/app.deb"));
    }
    let status = c.accepts(&format!("dpkg -s {PACKAGE}"));
    assert!(status.contains("Status: install ok installed"), "{status}");
}
