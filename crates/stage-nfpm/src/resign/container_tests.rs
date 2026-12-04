//! Whether the package managers accept a package the stage signed again:
//! `apk` on Alpine, `rpm` 6 on Fedora, `rpm` 4 on an EL 9 image, and `sqv`
//! and `dpkg` on Debian, each in a container that holds only the test's own
//! public keys.
//!
//! Every container test here is ignored in a plain run, since it needs a
//! docker daemon and its images; `task test:package-acceptance` pulls the
//! images and runs them.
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

/// The images the containers run, one `name=image` per line.
/// `task test:package-acceptance:pull` reads the same file and pulls each
/// image, with retries, before these tests start a container.
const IMAGES: &str = include_str!("acceptance-images.txt");

/// The names [`IMAGES`] lists: Alpine, a Fedora release whose `rpm` is
/// version 6, an EL 9 image whose `rpm` is version 4, and Debian.
const IMAGE_NAMES: [&str; 4] = ["alpine", "fedora", "el9", "debian"];

/// The image [`IMAGES`] lists under `name`.
fn image(name: &str) -> &'static str {
    IMAGES
        .lines()
        .filter_map(|line| line.split_once('='))
        .find(|(listed, _)| *listed == name)
        .map(|(_, image)| image.trim())
        .unwrap_or_else(|| panic!("acceptance-images.txt lists no image named {name}"))
}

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

/// Whether the docker daemon behind `program` answers `docker info`. An
/// installed client with a stopped daemon answers `--version` and nothing
/// else, so the client alone says nothing about whether a container starts.
fn daemon_answers(program: &Path) -> bool {
    Command::new(program)
        .arg("info")
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Whether the tests can run here: the signers, and a docker daemon that
/// answers. Without either the test prints why it skipped and passes, and
/// fails where `CI` is set.
fn needs() -> bool {
    if !tools_present(&["gpg", "openssl"]) {
        return false;
    }
    if daemon_answers(Path::new("docker")) {
        return true;
    }
    assert!(
        !anodizer_core::env_source::runs_under_ci(),
        "a docker daemon that answers `docker info` is required under CI"
    );
    eprintln!("skipped: no docker daemon answers `docker info`");
    false
}

/// The skip decision asks the daemon, so a host with the docker client and
/// no running daemon skips where it used to fail at `docker run`.
#[test]
fn the_docker_probe_asks_the_daemon_and_not_only_the_client() {
    let dir = tempfile::tempdir().unwrap();
    for (name, info_exit, answers) in [("stopped", 1, false), ("running", 0, true)] {
        let client = dir.path().join(name);
        anodizer_core::test_helpers::fake_tool::write_executable_script(
            &client,
            &format!("#!/bin/sh\n[ \"$1\" = info ] && exit {info_exit}\nexit 0\n"),
        );
        assert_eq!(daemon_answers(&client), answers, "{name}");
    }
    assert!(!daemon_answers(&dir.path().join("absent")));
}

/// Every image is listed once, as `repository:tag` with a tag that names a
/// release, so the pull step and the tests read the same four images.
#[test]
fn every_acceptance_image_is_listed_once_under_a_release_tag() {
    let listed: Vec<(&str, &str)> = IMAGES
        .lines()
        .filter_map(|line| line.split_once('='))
        .collect();
    assert_eq!(
        listed.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
        IMAGE_NAMES
    );
    assert_eq!(IMAGES.lines().count(), IMAGE_NAMES.len(), "{IMAGES}");
    for name in IMAGE_NAMES {
        let (_, tag) = image(name)
            .split_once(':')
            .unwrap_or_else(|| panic!("{name} names no tag"));
        assert!(!tag.is_empty() && tag != "latest", "{name}: {tag}");
    }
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
    rpm_accepts_the_packages(image("fedora"), 6, &["app.rpm", "v4.src.rpm", "v6.src.rpm"]);
}

#[test]
#[ignore = "needs docker; run through `task test:package-acceptance`"]
fn rpm_4_accepts_a_binary_rpm_and_a_v4_source_rpm_signed_again() {
    rpm_accepts_the_packages(image("el9"), 4, &["app.rpm", "v4.src.rpm"]);
}

#[test]
#[ignore = "needs docker; run through `task test:package-acceptance`"]
fn apk_verifies_and_installs_an_apk_signed_again_once_its_key_is_trusted() {
    if !needs() {
        return;
    }
    let staged = Staged::new();
    let c = Container::start(image("alpine"), staged.dir.path());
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

/// Split the `ar` archive `$1` into its members in the current directory,
/// with the perl a Debian image ships: the image holds no `ar`, and
/// installing one would put a package mirror between the check and its
/// result.
const AR_EXTRACT: &str = r#"perl -e 'open F,"<",$ARGV[0] or die;binmode F;read F,$m,8;while(read(F,$h,60)==60){($n,$s)=(unpack("A16 A12 A6 A6 A8 A10 a2",$h))[0,5];$n=~s{/$}{};read F,$d,$s;open O,">",$n or die;binmode O;print O $d;close O;read F,$p,1 if $s%2}'"#;

#[test]
#[ignore = "needs docker; run through `task test:package-acceptance`"]
fn debian_verifies_the_signature_member_of_a_deb_signed_again_and_dpkg_installs_it() {
    if !needs() {
        return;
    }
    let staged = Staged::new();
    let c = Container::start(image("debian"), staged.dir.path());
    // `sqv` is the OpenPGP verifier the image ships, the one apt checks
    // its archives with; nothing is installed, so the check needs no
    // network.
    c.accepts("sqv --version");
    // The signature is over the three members in this order, concatenated.
    let verify = |keyring: &str| {
        format!(
            "cat debian-binary control.tar.* data.tar.* > message && \
             sqv --keyring /in/{keyring}/public.asc _gpgorigin message"
        )
    };
    for (at, (label, key)) in staged.keys.iter().enumerate() {
        let members = c.accepts(&format!(
            "mkdir -p /w/{label} && cd /w/{label} && {AR_EXTRACT} /in/{label}/app.deb && ls -A"
        ));
        assert!(members.contains("_gpgorigin"), "{members}");
        let (other, _) = &staged.keys[(at + 1) % staged.keys.len()];
        c.refuses(&format!("cd /w/{label} && {}", verify(other)));
        // sqv prints the fingerprint of each key whose signature is good.
        let verdict = c.accepts(&format!("cd /w/{label} && {}", verify(label)));
        assert!(
            verdict.to_uppercase().contains(&key.key_id),
            "no good signature by {} on {label}/app.deb:\n{verdict}",
            key.key_id
        );
        c.accepts(&format!("dpkg -i /in/{label}/app.deb"));
    }
    let status = c.accepts(&format!("dpkg -s {PACKAGE}"));
    assert!(status.contains("Status: install ok installed"), "{status}");
}
