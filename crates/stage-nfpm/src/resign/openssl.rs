//! The openssl runs of the package-sign stage: an apk signature is an RSA
//! PKCS#1 v1.5 signature over the SHA-1 digest of the control member.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail};

use anodizer_core::harness_signing::{path_for_subprocess_env, private_work_dir};
use anodizer_core::log::StageLogger;
use anodizer_core::run::ToolLimit;

use super::gpg::failure_text;

/// The variable openssl reads the key's passphrase from. Its name ends in
/// `_PASSPHRASE`, so the child-env redactor masks the value in every line.
pub(super) const PASSPHRASE_ENV: &str = "ANODIZER_APK_KEY_PASSPHRASE";

/// An RSA private key (PEM, PKCS#1 or PKCS#8, encrypted or not) openssl
/// signs an apk with, and the public key derived from it.
pub(super) struct ApkKey {
    program: String,
    key_file: PathBuf,
    passphrase: Option<String>,
    work: tempfile::TempDir,
    public_key: PathBuf,
}

impl ApkKey {
    /// Read the private key and derive its public key.
    ///
    /// # Errors
    ///
    /// The run outlives `limit`, or openssl cannot be started. A `String`
    /// error is openssl's own reason, for the caller to word.
    pub(super) fn load(
        program: &str,
        key_file: &Path,
        passphrase: Option<String>,
        limit: &ToolLimit,
        log: &StageLogger,
        key_label: &str,
    ) -> Result<std::result::Result<Self, String>> {
        let work = private_work_dir().context("package-sign: create a work directory")?;
        let key = Self {
            program: program.to_string(),
            key_file: key_file.to_path_buf(),
            passphrase,
            public_key: work.path().join("public.pem"),
            work,
        };
        let mut cmd = key.command();
        cmd.arg("pkey").arg("-in");
        key.private_key_args(&mut cmd);
        cmd.arg("-pubout")
            .arg("-out")
            .arg(path_for_subprocess_env(&key.public_key));
        let (output, log) = key.run(&mut cmd, limit, log, &format!("reading {key_label}"))?;
        if !output.status.success() {
            return Ok(Err(failure_text(&log, &output.stderr)));
        }
        Ok(Ok(key))
    }

    fn command(&self) -> Command {
        anodizer_core::tool_detect::command(&self.program)
    }

    /// The key file and its passphrase source. The passphrase is always
    /// named, an empty one included, so an encrypted key with none set fails
    /// at once where openssl would otherwise ask the terminal.
    fn private_key_args(&self, cmd: &mut Command) {
        cmd.arg(path_for_subprocess_env(&self.key_file))
            .arg("-passin")
            .arg(format!("env:{PASSPHRASE_ENV}"))
            .env(PASSPHRASE_ENV, self.passphrase.as_deref().unwrap_or(""));
    }

    fn run(
        &self,
        cmd: &mut Command,
        limit: &ToolLimit,
        log: &StageLogger,
        what: &str,
    ) -> Result<(std::process::Output, StageLogger)> {
        let log = log.with_child_env(cmd);
        let argv: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        log.verbose(&log.redact(&format!("running {} {}", self.program, argv.join(" "))));
        let output = limit.capture(cmd, &log, what)?;
        Ok((output, log))
    }

    fn work_file(&self, name: &str, contents: &[u8]) -> Result<PathBuf> {
        let path = self.work.path().join(name);
        std::fs::write(&path, contents).with_context(|| {
            format!(
                "package-sign: write {}",
                anodizer_core::path_util::display_path(&path)
            )
        })?;
        Ok(path)
    }

    /// The RSA signature over the SHA-1 digest of `control`, the control
    /// gzip member as the package holds it. The same key and member always
    /// give the same bytes.
    ///
    /// # Errors
    ///
    /// The run outlives `limit` (the error names the `timeout` key), or
    /// openssl fails.
    pub(super) fn sign(
        &self,
        control: &[u8],
        limit: &ToolLimit,
        log: &StageLogger,
        what: &str,
    ) -> Result<Vec<u8>> {
        let control_path = self.work_file("control.tar.gz", control)?;
        let signature_path = self.work.path().join("signature.bin");
        let mut cmd = self.command();
        cmd.args(["dgst", "-sha1", "-sign"]);
        self.private_key_args(&mut cmd);
        cmd.arg("-out")
            .arg(path_for_subprocess_env(&signature_path))
            .arg(path_for_subprocess_env(&control_path));
        let (output, log) = self.run(&mut cmd, limit, log, what)?;
        if !output.status.success() {
            bail!(
                "package-sign: openssl failed {what}: {}",
                failure_text(&log, &output.stderr)
            );
        }
        std::fs::read(&signature_path).with_context(|| {
            format!(
                "package-sign: read the signature openssl wrote to {}",
                anodizer_core::path_util::display_path(&signature_path)
            )
        })
    }

    /// Whether `signature` is this key's signature over `control`.
    ///
    /// # Errors
    ///
    /// The run outlives `limit`, or openssl cannot be started.
    pub(super) fn verifies(
        &self,
        control: &[u8],
        signature: &[u8],
        limit: &ToolLimit,
        log: &StageLogger,
        what: &str,
    ) -> Result<bool> {
        let control_path = self.work_file("verify-control.tar.gz", control)?;
        let signature_path = self.work_file("verify-signature.bin", signature)?;
        let mut cmd = self.command();
        cmd.args(["dgst", "-sha1", "-verify"])
            .arg(path_for_subprocess_env(&self.public_key))
            .arg("-signature")
            .arg(path_for_subprocess_env(&signature_path))
            .arg(path_for_subprocess_env(&control_path));
        Ok(self.run(&mut cmd, limit, log, what)?.0.status.success())
    }
}
