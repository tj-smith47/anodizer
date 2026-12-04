//! The gpg runs of the package-sign stage: importing a release key into a
//! keyring of its own, making a detached signature at a fixed time, and
//! checking a signature against the key.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail};

use anodizer_core::harness_signing::{TempKeyring, path_for_subprocess_env, private_work_dir};
use anodizer_core::log::StageLogger;
use anodizer_core::package_signature::sole_signature_issuers;
use anodizer_core::run::ToolLimit;

/// One `sec` or `ssb` record of a secret key listing.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct SecretKey {
    /// The key id, 16 upper-case hex digits.
    pub(super) id: String,
    /// The creation time, in Unix seconds.
    pub(super) created: i64,
    /// Whether the key itself can sign.
    pub(super) signs: bool,
}

/// What `gpg --with-colons --list-secret-keys` says about a keyring.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct SecretKeys {
    /// The key id of every primary key and subkey, 16 upper-case hex digits.
    pub(super) key_ids: Vec<String>,
    /// How many primary keys the listing holds.
    pub(super) primaries: usize,
    /// Every primary key and subkey, in listing order.
    pub(super) keys: Vec<SecretKey>,
}

impl SecretKeys {
    /// The creation time of the key gpg signs with. `selected` is the key
    /// id or fingerprint the config picks; without one gpg takes the newest
    /// key that can sign.
    pub(super) fn signer_creation(&self, selected: Option<&str>) -> i64 {
        let wanted = selected.map(|id| id.trim_start_matches("0x").to_ascii_uppercase());
        let picked = wanted.as_deref().and_then(|wanted| {
            self.keys
                .iter()
                .find(|key| wanted.ends_with(&key.id) || key.id.ends_with(wanted))
        });
        if let Some(key) = picked {
            return key.created;
        }
        let signers = self.keys.iter().filter(|key| key.signs);
        signers.map(|key| key.created).max().unwrap_or_else(|| {
            // No capability column: any key may be the one that signs.
            self.keys.iter().map(|key| key.created).max().unwrap_or(0)
        })
    }
}

/// Read the `sec` and `ssb` records of a colon listing.
pub(super) fn parse_secret_keys(listing: &str) -> SecretKeys {
    let mut keys = SecretKeys::default();
    for line in listing.lines() {
        let fields: Vec<&str> = line.split(':').collect();
        let record = fields.first().copied().unwrap_or_default();
        if record != "sec" && record != "ssb" {
            continue;
        }
        if record == "sec" {
            keys.primaries += 1;
        }
        let Some(id) = fields.get(4).filter(|id| id.len() == 16) else {
            continue;
        };
        let id = id.to_ascii_uppercase();
        keys.key_ids.push(id.clone());
        keys.keys.push(SecretKey {
            id,
            created: fields.get(5).and_then(|c| c.parse().ok()).unwrap_or(0),
            // Lower-case letters are the key's own capabilities; upper-case
            // ones sum up the whole key.
            signs: fields.get(11).is_some_and(|caps| caps.contains('s')),
        });
    }
    keys
}

/// A secret key gpg signs with: one imported from a key file into a
/// keyring of its own, or one named in the runner's own keyring.
pub(super) struct GpgKey {
    program: String,
    /// `None` signs from the keyring gpg finds by itself.
    keyring: Option<TempKeyring>,
    /// Holds the message and signature files of one run at a time.
    work: tempfile::TempDir,
    local_user: Option<String>,
    /// The key id or fingerprint the config picks among the file's keys.
    selected: Option<String>,
    passphrase: Option<String>,
    keys: SecretKeys,
}

/// The first lines of a tool's stderr that say why it failed, on one line.
pub(super) fn failure_text(log: &StageLogger, stderr: &[u8]) -> String {
    let text = log.redact(String::from_utf8_lossy(stderr).trim());
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("; ")
}

impl GpgKey {
    /// Import the key file into a new keyring that is removed with this value.
    ///
    /// `key_id` picks the key or subkey that signs, as nfpm's `key_id` does;
    /// without it gpg takes the newest signing subkey, else the primary key.
    ///
    /// # Errors
    ///
    /// gpg cannot be run, refuses the file, or the file holds no secret key
    /// or more than one primary key. `key_label` names the key in the error.
    pub(super) fn import(
        program: &str,
        key_file: &Path,
        key_id: Option<&str>,
        passphrase: Option<String>,
        limit: &ToolLimit,
        log: &StageLogger,
        key_label: &str,
    ) -> Result<Self> {
        let mut keyring = TempKeyring::create(super::STAGE)?;
        keyring.log_to(log.clone());
        let mut key = Self {
            program: program.to_string(),
            keyring: Some(keyring),
            work: private_work_dir().context("package-sign: create a work directory")?,
            local_user: key_id.map(|id| format!("{id}!")),
            selected: key_id.map(str::to_string),
            passphrase,
            keys: SecretKeys::default(),
        };
        let mut cmd = key.command();
        // After `--`, a file name starting with `-` is no option.
        cmd.args(["--import", "--"])
            .arg(path_for_subprocess_env(key_file));
        let output = key.run(&mut cmd, &[], limit, log, &format!("importing {key_label}"))?;
        if !output.status.success() {
            bail!(
                "package-sign: gpg could not import {key_label}: {}",
                failure_text(log, &output.stderr)
            );
        }
        key.keys = key.list(&[], limit, log, key_label)?;
        if key.keys.primaries > 1 {
            bail!(
                "package-sign: {key_label} holds {} secret keys; export the one key the packages \
                 are signed with into the file",
                key.keys.primaries
            );
        }
        Ok(key)
    }

    /// Use the secret key `name` selects in the keyring gpg finds by itself
    /// (`GNUPGHOME`, else the user's), as `rpmbuild --sign` does.
    ///
    /// # Errors
    ///
    /// gpg cannot be run, or the keyring holds no secret key of that name, or
    /// more than one.
    pub(super) fn ambient(
        program: &str,
        name: &str,
        passphrase: Option<String>,
        limit: &ToolLimit,
        log: &StageLogger,
        key_label: &str,
    ) -> Result<Self> {
        let mut key = Self {
            program: program.to_string(),
            keyring: None,
            work: private_work_dir().context("package-sign: create a work directory")?,
            local_user: Some(name.to_string()),
            selected: None,
            passphrase,
            keys: SecretKeys::default(),
        };
        key.keys = key.list(&[name], limit, log, key_label)?;
        if key.keys.primaries > 1 {
            bail!(
                "package-sign: {key_label} names {} secret keys of the runner's keyring; name \
                 the one key the source rpm is signed with by its fingerprint",
                key.keys.primaries
            );
        }
        Ok(key)
    }

    /// The key ids of the key and its subkeys.
    pub(super) fn key_ids(&self) -> &[String] {
        &self.keys.key_ids
    }

    /// Whether a passphrase was resolved for the key.
    pub(super) fn has_passphrase(&self) -> bool {
        self.passphrase.is_some()
    }

    /// The time a signature made with this key carries: `wanted`, or the
    /// creation time of the key that signs when that is later, since gpg
    /// refuses to sign with a key made after the signature.
    pub(super) fn signing_time(&self, wanted: Option<u64>) -> i64 {
        wanted
            .and_then(|t| i64::try_from(t).ok())
            .unwrap_or(0)
            .max(self.keys.signer_creation(self.selected.as_deref()))
    }

    fn command(&self) -> Command {
        let mut cmd = anodizer_core::tool_detect::command(&self.program);
        // The failure text is read for the word "passphrase", so gpg must
        // not translate it.
        cmd.env("LC_ALL", "C");
        if let Some(keyring) = &self.keyring {
            // The keyring is the stage's own, so no options file is read.
            cmd.arg("--no-options")
                .arg("--homedir")
                .arg(path_for_subprocess_env(keyring.home()));
        }
        cmd.args(["--batch", "--no-tty"]);
        cmd
    }

    /// Run `cmd`, writing `stdin` to it when there is any.
    fn run(
        &self,
        cmd: &mut Command,
        stdin: &[u8],
        limit: &ToolLimit,
        log: &StageLogger,
        what: &str,
    ) -> Result<std::process::Output> {
        let argv: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        log.verbose(&log.redact(&format!("running {} {}", self.program, argv.join(" "))));
        if stdin.is_empty() {
            return limit.capture(cmd, log, what);
        }
        cmd.stdin(std::process::Stdio::piped());
        limit.capture_with_stdin(cmd, stdin, log, what)
    }

    fn list(
        &self,
        names: &[&str],
        limit: &ToolLimit,
        log: &StageLogger,
        key_label: &str,
    ) -> Result<SecretKeys> {
        let mut cmd = self.command();
        // After `--`, a key name starting with `-` is no option.
        cmd.args(["--with-colons", "--list-secret-keys", "--"])
            .args(names);
        let output = self.run(&mut cmd, &[], limit, log, &format!("reading {key_label}"))?;
        let keys = parse_secret_keys(&String::from_utf8_lossy(&output.stdout));
        if !output.status.success() || keys.key_ids.is_empty() {
            let detail = failure_text(log, &output.stderr);
            bail!(
                "package-sign: gpg finds no secret key for {key_label}{}",
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(": {detail}")
                }
            );
        }
        Ok(keys)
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

    /// A binary detached SHA-256 signature over `message`, dated `time`: one
    /// OpenPGP signature packet that names this key or one of its subkeys.
    ///
    /// The passphrase goes to gpg on its standard input, so no argument and
    /// no log line carries it. `--no-armor` overrides an `armor` line in the
    /// runner's `gpg.conf`.
    ///
    /// # Errors
    ///
    /// The run outlives `limit` (the error names the `timeout` key), gpg
    /// writes anything but one binary signature packet by this key, or gpg
    /// fails; a `String` error is gpg's own reason, for the caller to word.
    pub(super) fn sign(
        &self,
        message: &[u8],
        time: i64,
        limit: &ToolLimit,
        log: &StageLogger,
        what: &str,
    ) -> Result<std::result::Result<Vec<u8>, String>> {
        let message_path = self.work_file("message.bin", message)?;
        let signature_path = self.work.path().join("signature.bin");
        wait_out_the_second(time, clock_seconds, std::thread::sleep);
        let mut cmd = self.command();
        cmd.args([
            "--yes",
            "--pinentry-mode",
            "loopback",
            "--passphrase-fd",
            "0",
        ])
        .arg(format!("--faked-system-time={time}!"))
        .args(["--digest-algo", "SHA256"]);
        if let Some(user) = &self.local_user {
            cmd.arg("--local-user").arg(user);
        }
        cmd.arg("--no-armor")
            .arg("--detach-sign")
            .arg("--output")
            .arg(path_for_subprocess_env(&signature_path))
            .arg(path_for_subprocess_env(&message_path));
        let mut stdin = self.passphrase.clone().unwrap_or_default().into_bytes();
        stdin.push(b'\n');
        let output = self.run(&mut cmd, &stdin, limit, log, what)?;
        if !output.status.success() {
            return Ok(Err(failure_text(log, &output.stderr)));
        }
        let signature = std::fs::read(&signature_path).with_context(|| {
            format!(
                "package-sign: read the signature gpg wrote to {}",
                anodizer_core::path_util::display_path(&signature_path)
            )
        })?;
        let issuers = sole_signature_issuers(&signature).with_context(|| {
            format!("package-sign: {what}: the signature gpg wrote cannot be used")
        })?;
        if let Some(other) = issuers.iter().find(|id| !self.keys.key_ids.contains(id)) {
            bail!(
                "package-sign: {what}: gpg signed with key {other}, which is not the key asked \
                 for ({})",
                self.keys.key_ids.join(", ")
            );
        }
        Ok(Ok(signature))
    }

    /// Whether `signature` (binary or armored) is a good signature over
    /// `message` by a key of this keyring.
    ///
    /// # Errors
    ///
    /// The run outlives `limit`, or gpg cannot be started.
    pub(super) fn verifies(
        &self,
        message: &[u8],
        signature: &[u8],
        limit: &ToolLimit,
        log: &StageLogger,
        what: &str,
    ) -> Result<bool> {
        let message_path = self.work_file("verify-message.bin", message)?;
        let signature_path = self.work_file("verify-signature.bin", signature)?;
        let mut cmd = self.command();
        cmd.arg("--verify")
            .arg(path_for_subprocess_env(&signature_path))
            .arg(path_for_subprocess_env(&message_path));
        Ok(self.run(&mut cmd, &[], limit, log, what)?.status.success())
    }
}

/// The clock's time in seconds since the epoch.
fn clock_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0)
}

/// How far ahead of the clock a signing time is still waited for.
const NEAR_SECONDS: i64 = 2;

/// Wait until the clock has passed `time` when `time` is the clock's
/// current second or one of the next [`NEAR_SECONDS`].
///
/// gpg reads `--faked-system-time=<time>!` against its own clock: a time
/// equal to the clock's second is taken as no faked time at all, and the
/// signature is then dated by the clock, one second later when the second
/// ends before gpg signs. Once the clock is past `time` gpg holds it fixed.
pub(super) fn wait_out_the_second(
    time: i64,
    now: impl Fn() -> i64,
    sleep: impl Fn(std::time::Duration),
) {
    loop {
        let current = now();
        if current > time || time > current + NEAR_SECONDS {
            return;
        }
        sleep(std::time::Duration::from_millis(20));
    }
}
