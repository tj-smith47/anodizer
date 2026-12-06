//! What a test of package signing needs: whether the signers run on this
//! host, the package fixtures under
//! `crates/core/src/package_signature/fixtures/`, and a set of release keys.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Whether every tool in `tools` runs (`gpg`, `openssl`, `rpm`, …). A test
/// that needs them returns early when this is false: the first tool that
/// does not run is named on stderr and the test passes as skipped.
///
/// `openssl` is asked for `version`, which every build answers; any other
/// tool for `--version`.
///
/// ```no_run
/// # use anodizer_core::test_helpers::package_signing::tools_present;
/// if !tools_present(&["gpg", "openssl"]) {
///     return;
/// }
/// ```
///
/// # Panics
///
/// A tool does not run and `CI` is set
/// ([`runs_under_ci`](crate::env_source::runs_under_ci)), where a skipped
/// test would pass unseen.
pub fn tools_present(tools: &[&str]) -> bool {
    for tool in tools {
        let probe = if *tool == "openssl" {
            "version"
        } else {
            "--version"
        };
        let runs = Command::new(tool)
            .arg(probe)
            .output()
            .is_ok_and(|o| o.status.success());
        if !runs {
            assert!(
                !crate::env_source::runs_under_ci(),
                "{tool} is required under CI"
            );
            eprintln!("skipped: {tool} is not installed");
            return false;
        }
    }
    true
}

/// `path` as the gpg on `PATH` reads it, for `--homedir`, `GNUPGHOME` and
/// every file argument. The gpg Git for Windows ships reads a drive-letter
/// home (`C:\…`) as a file name under its working directory, and Gpg4win
/// reads no `/c/…` path
/// ([`path_for_subprocess_env`](crate::harness_signing::path_for_subprocess_env)).
///
/// ```no_run
/// # use anodizer_core::test_helpers::package_signing::gpg_path;
/// let mut gpg = std::process::Command::new("gpg");
/// gpg.arg("--verify").arg(gpg_path(std::path::Path::new("app.sig")));
/// ```
pub fn gpg_path(path: &Path) -> String {
    crate::harness_signing::path_for_subprocess_env(path)
}

/// A `gpg` run whose home is `home`: `gpg --homedir <home>`, the home
/// spelled by [`gpg_path`].
///
/// ```no_run
/// # use anodizer_core::test_helpers::package_signing::gpg_in_home;
/// let listing = gpg_in_home(std::path::Path::new("home"))
///     .args(["--with-colons", "--list-secret-keys"])
///     .output();
/// ```
pub fn gpg_in_home(home: &Path) -> Command {
    let mut cmd = Command::new("gpg");
    cmd.arg("--homedir").arg(gpg_path(home));
    cmd
}

/// `path` as a test writes it into a YAML config: with `/` between its
/// components, which a double-quoted scalar holds unchanged. A Windows path
/// written with `\` is read there as escapes (`"C:\Users"` fails on `\U`).
///
/// ```
/// # use anodizer_core::test_helpers::package_signing::config_path;
/// let key_file = config_path(std::path::Path::new("/keys/release.asc"));
/// let yaml = format!("signature: {{ key_file: \"{key_file}\" }}");
/// assert_eq!(yaml, r#"signature: { key_file: "/keys/release.asc" }"#);
/// ```
pub fn config_path(path: &Path) -> String {
    crate::util::normalize_path_separators(&path.to_string_lossy())
}

/// The bytes of the package fixture `name` (`signed.deb`, `unsigned.rpm`,
/// `signed2.apk`, `rpmbuild-v6.rsa.src.rpm`, …).
///
/// # Panics
///
/// No fixture has that name.
pub fn package_fixture(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/package_signature/fixtures")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// Where the reserved space of an rpm's signature header lies in `rpm` (tag
/// 999 or 1008), read from the header's index; `None` for a package with
/// none, which is every rpm nfpm builds.
///
/// ```no_run
/// # use anodizer_core::test_helpers::package_signing::{package_fixture, rpm_reserve};
/// let rpm = package_fixture("rpmbuild-v6.src.rpm");
/// let reserve = rpm_reserve(&rpm).expect("rpmbuild leaves a reserve");
/// assert!(rpm[reserve].iter().all(|b| *b == 0));
/// ```
pub fn rpm_reserve(rpm: &[u8]) -> Option<std::ops::Range<usize>> {
    const LEAD: usize = 96;
    let word = |at: usize| -> Option<usize> {
        let bytes: [u8; 4] = rpm.get(at..at + 4)?.try_into().ok()?;
        Some(u32::from_be_bytes(bytes) as usize)
    };
    let entries = word(LEAD + 8)?;
    let store = LEAD + 16 + entries * 16;
    (0..entries).find_map(|i| {
        let at = LEAD + 16 + i * 16;
        let tag = word(at)?;
        [999, 1008].contains(&tag).then_some(())?;
        let start = store + word(at + 8)?;
        Some(start..start + word(at + 12)?)
    })
}

/// The release keys of a package-signing test: a gpg home holding one
/// `rsa2048` signing key with no passphrase, that key exported to a file,
/// and an RSA key pair for the apk. The gpg agent of the home is ended when
/// the value drops.
///
/// ```no_run
/// # use anodizer_core::test_helpers::package_signing::ReleaseKeys;
/// let keys = ReleaseKeys::new();
/// for (name, value) in keys.envs() {
///     println!("{name}={}", value.display());
/// }
/// ```
pub struct ReleaseKeys {
    /// Kept so the home lives as long as the keys.
    _home: tempfile::TempDir,
    gnupg: String,
    files: tempfile::TempDir,
}

impl ReleaseKeys {
    /// Make the keys.
    ///
    /// # Panics
    ///
    /// `gpg` or `openssl` does not run or fails.
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        let home = tempfile::TempDir::new().unwrap();
        let gnupg = gpg_path(home.path());
        let files = tempfile::TempDir::new().unwrap();
        let keys = Self {
            _home: home,
            gnupg,
            files,
        };
        keys.gpg(&[
            "--quick-gen-key",
            "release-test@example.invalid",
            "rsa2048",
            "sign",
            "never",
        ]);
        std::fs::write(
            keys.gpg_key(),
            keys.gpg(&["--armor", "--export-secret-keys"]),
        )
        .unwrap();
        for args in [
            vec!["genrsa", "-out", "apk.pem", "2048"],
            vec!["pkey", "-in", "apk.pem", "-pubout", "-out", "apk.pub"],
        ] {
            let out = Command::new("openssl")
                .current_dir(keys.files.path())
                .args(&args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "openssl {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        keys
    }

    /// The gpg home, as the gpg on `PATH` reads it (`GNUPGHOME`).
    pub fn gnupg_home(&self) -> &str {
        &self.gnupg
    }

    /// The exported secret key a `key_file` names.
    pub fn gpg_key(&self) -> PathBuf {
        self.files.path().join("release.asc")
    }

    /// The apk's private key.
    pub fn apk_key(&self) -> PathBuf {
        self.files.path().join("apk.pem")
    }

    /// The apk's public key.
    pub fn apk_public_key(&self) -> PathBuf {
        self.files.path().join("apk.pub")
    }

    /// The variables a run holding the release keys reads: `GNUPGHOME`,
    /// `PKG_GPG_KEY` and `PKG_APK_KEY`.
    pub fn envs(&self) -> Vec<(&'static str, PathBuf)> {
        vec![
            ("GNUPGHOME", PathBuf::from(&self.gnupg)),
            ("PKG_GPG_KEY", self.gpg_key()),
            ("PKG_APK_KEY", self.apk_key()),
        ]
    }

    /// The long id of the gpg key, in upper case.
    pub fn key_id(&self) -> String {
        let listing =
            String::from_utf8(self.gpg(&["--with-colons", "--list-secret-keys"])).unwrap();
        listing
            .lines()
            .find(|l| l.starts_with("sec:"))
            .and_then(|l| l.split(':').nth(4))
            .expect("the secret key's id")
            .to_uppercase()
    }

    /// What `gpg <args>` prints in the home.
    ///
    /// # Panics
    ///
    /// gpg fails.
    pub fn gpg(&self, args: &[&str]) -> Vec<u8> {
        let out = super::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("gpg");
                cmd.env("GNUPGHOME", &self.gnupg)
                    .args(["--batch", "--no-tty", "--pinentry-mode", "loopback"])
                    .args(["--passphrase", ""])
                    .args(args);
                cmd
            },
            "gpg",
        );
        assert!(
            out.status.success(),
            "gpg {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    }

    /// Whether gpg, holding the key, accepts `signature` over `message`.
    pub fn gpg_verifies(&self, message: &[u8], signature: &[u8]) -> bool {
        let scratch = tempfile::TempDir::new().unwrap();
        let message_path = scratch.path().join("message");
        let signature_path = scratch.path().join("signature");
        std::fs::write(&message_path, message).unwrap();
        std::fs::write(&signature_path, signature).unwrap();
        super::output_with_spawn_retry(
            || {
                let mut cmd = Command::new("gpg");
                cmd.env("GNUPGHOME", &self.gnupg)
                    .args(["--batch", "--no-tty", "--verify"])
                    .arg(gpg_path(&signature_path))
                    .arg(gpg_path(&message_path));
                cmd
            },
            "gpg",
        )
        .status
        .success()
    }

    /// Whether openssl accepts `signature` as the apk key's RSA signature
    /// over the SHA-1 of `message`.
    pub fn openssl_verifies(&self, message: &[u8], signature: &[u8]) -> bool {
        let scratch = tempfile::TempDir::new().unwrap();
        std::fs::write(scratch.path().join("message"), message).unwrap();
        std::fs::write(scratch.path().join("signature"), signature).unwrap();
        Command::new("openssl")
            .current_dir(scratch.path())
            .args(["dgst", "-sha1", "-verify"])
            .arg(self.apk_public_key())
            .args(["-signature", "signature", "message"])
            .output()
            .unwrap()
            .status
            .success()
    }
}

impl Drop for ReleaseKeys {
    fn drop(&mut self) {
        let _ = Command::new("gpgconf")
            .env("GNUPGHOME", &self.gnupg)
            .args(["--kill", "gpg-agent"])
            .output();
    }
}
