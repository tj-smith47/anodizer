//! Ephemeral signing-key provisioning for the determinism harness.
//!
//! Generates one cosign keypair (ECDSA P-256, the only algorithm the
//! current cosign CLI supports for `generate-key-pair`) and one GPG
//! keypair (EdDSA ed25519, deterministic under RFC 8032) inside a
//! temp dir whose lifetime is bound to [`EphemeralSigningKeys`]. The
//! harness consumes both via env vars (`COSIGN_KEY`, `GPG_FINGERPRINT`,
//! `GNUPGHOME`, ...) so the sign stage never sees host credentials.
//!
//! Cosign signatures are non-deterministic regardless of key reuse —
//! ECDSA random-`k` makes byte equality impossible. The harness's
//! `build_report` auto-allowlists `stage=sign` drift so that stage
//! doesn't fail the run; signature *verification* is the right gate
//! and belongs downstream of the harness.

use crate::run::RecordedCommand as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail};
use tempfile::TempDir;

/// Cosign requires a non-empty `generate-key-pair` password; signature
/// output is independent of the password (it only encrypts the on-disk
/// private key). Hardcoded so a single value is used across runs.
///
/// Security note: this password is for the ephemeral test-harness-only
/// keypair generated inside a per-run tempdir. It never gates a
/// production signing key; it only encrypts the throwaway private key
/// in memory while the harness drives a hermetic rebuild. The cosign
/// signature itself is non-deterministic regardless (ECDSA random-k),
/// so verifying the harness output downstream is the real gate.
const HARNESS_COSIGN_PASSWORD: &str = "anodizer-harness";

/// EdDSA ed25519 keypair config template for `gpg --batch --gen-key`.
/// `%no-protection` skips the passphrase prompt; ed25519 + an SDE-fixed
/// signing time gives byte-stable detached signatures per RFC 8032.
/// `Creation-Date: {creation}` is filled in at provision time so the
/// key's creation timestamp matches the harness's fixed epoch — sign
/// calls that use `--faked-system-time=<sde>` would otherwise see the
/// key as "not yet existing at that time" and bail with `Unusable
/// secret key`.
const HARNESS_GPG_BATCH_TEMPLATE: &str = "%no-protection
Key-Type: EDDSA
Key-Curve: ed25519
Subkey-Type: EDDSA
Subkey-Curve: ed25519
Name-Real: Anodizer Harness
Name-Email: harness@anodizer.invalid
Creation-Date: {creation}
Expire-Date: 0
%commit
";

/// Ephemeral signing keys. Dropping the struct removes the temp dir and
/// all keys with it.
pub struct EphemeralSigningKeys {
    /// Encrypted cosign private-key contents (PEM). Read by
    /// `cosign sign-blob --key=env://COSIGN_KEY`.
    pub cosign_key_contents: String,
    /// Password for [`Self::cosign_key_contents`], set as
    /// `COSIGN_PASSWORD` env var.
    pub cosign_password: String,
    /// `GNUPGHOME` directory holding the ephemeral keyring.
    pub gnupg_home: PathBuf,
    /// GPG long key id (16 hex chars) for `gpg --local-user` — exposed
    /// to user configs as `{{ Env.GPG_FINGERPRINT }}`.
    pub gpg_fingerprint: String,
    /// Path to the armored secret-key file (consumed by nfpm via the
    /// `GPG_KEY_PATH` env var when packaging signed deb/rpm).
    pub gpg_key_path: PathBuf,
    /// Path to a PEM RSA private key consumed by nfpm's apk packager via
    /// the `APK_PRIVATE_KEY_PATH` env var. `None` when `openssl` is
    /// unavailable (apk then builds unsigned, as before).
    pub apk_key_path: Option<PathBuf>,
    /// Ends the keyring's gpg-agent. Declared before `_tmpdir` so the agent
    /// is ended while its home still exists.
    agent: AgentGuard,
    /// Keeps the tmpdir alive for the harness's run loop. Dropped
    /// when [`EphemeralSigningKeys`] goes out of scope.
    _tmpdir: TempDir,
}

/// How long `gpgconf --launch` / `--kill gpg-agent` may take.
const GPGCONF_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

/// What `gpgconf` is asked to do with the agent of a home.
#[derive(Clone, Copy)]
enum AgentAction {
    Launch,
    Kill,
}

impl AgentAction {
    fn flag(self) -> &'static str {
        match self {
            Self::Launch => "--launch",
            Self::Kill => "--kill",
        }
    }
}

/// Runs `gpgconf <action> gpg-agent` for `home` under [`GPGCONF_LIMIT`],
/// returning why it failed. Only a launch leaves the process it starts
/// running when gpgconf returns, so the agent outlives it; a kill starts
/// nothing that may stay.
fn run_gpgconf(
    action: AgentAction,
    home: &Path,
    log: &crate::log::StageLogger,
) -> Result<(), String> {
    let mut cmd = Command::new("gpgconf");
    cmd.args([action.flag(), "gpg-agent"])
        .env("GNUPGHOME", path_for_subprocess_env(home));
    let log = log.with_child_env(&cmd);
    let label = format!("gpgconf {} gpg-agent", action.flag());
    let limit = crate::run::fixed_limit(GPGCONF_LIMIT);
    let run = match action {
        AgentAction::Launch => {
            crate::run::run_capture_timeout_leaving_daemons(&mut cmd, &log, &label, limit)
        }
        AgentAction::Kill => crate::run::run_capture_timeout(&mut cmd, &log, &label, limit),
    };
    match run {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) => Err(format!(
            "{}: {}",
            crate::text::exit_text(output.status.code()),
            log.redact(String::from_utf8_lossy(&output.stderr).trim())
        )),
        Err(e) => Err(format!("{e:#}")),
    }
}

/// The homes whose gpg-agent an [`AgentGuard`] has not ended yet, read by
/// [`end_open_agents`] when anodizer exits without running destructors.
static OPEN_AGENT_HOMES: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

fn open_agent_homes() -> std::sync::MutexGuard<'static, Vec<PathBuf>> {
    OPEN_AGENT_HOMES.lock().unwrap_or_else(|p| p.into_inner())
}

/// The temporary directories of the keyrings still open, each holding the
/// secret keys imported into its home. [`end_open_agents`] removes them when
/// anodizer exits without running destructors.
static OPEN_KEYRING_ROOTS: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

fn open_keyring_roots() -> std::sync::MutexGuard<'static, Vec<PathBuf>> {
    OPEN_KEYRING_ROOTS.lock().unwrap_or_else(|p| p.into_inner())
}

/// Ends the gpg-agent of a harness keyring's home when dropped, from the
/// moment the home exists: a provisioning step that fails after the launch
/// would otherwise leave the agent running with handles into the removed
/// home. While it lives the home is recorded, so an exit that runs no
/// destructor (Ctrl+C, `--timeout`) ends the agent through
/// [`end_open_agents`], which also removes the keyring's directory when the
/// guard records one ([`AgentGuard::owning`]).
struct AgentGuard {
    home: PathBuf,
    /// The temporary directory holding the home, recorded for the exit path.
    root: Option<PathBuf>,
    /// Where the drop reports an agent it could not end.
    log: crate::log::StageLogger,
}

impl AgentGuard {
    fn new(home: PathBuf) -> Self {
        open_agent_homes().push(home.clone());
        Self {
            home,
            root: None,
            log: crate::log::StageLogger::new("harness-signing", crate::log::Verbosity::Quiet),
        }
    }
}

impl AgentGuard {
    /// A guard for `home` that also records `root`, the temporary directory
    /// holding it, so an exit that runs no destructor removes the keys.
    fn owning(home: PathBuf, root: &Path) -> Self {
        open_keyring_roots().push(root.to_path_buf());
        let mut guard = Self::new(home);
        guard.root = Some(root.to_path_buf());
        guard
    }
}

impl Drop for AgentGuard {
    /// Left running, the agent outlives the deleted home, and on Windows it
    /// holds the handles it inherited from the run that started it.
    ///
    /// The kill is held to [`GPGCONF_LIMIT`] and its failure only logged, so
    /// a gpgconf that hangs or is missing cannot fail the run. A gpgconf that
    /// hangs holds the drop for about 15 s: the 10 s limit, then up to the
    /// 5 s the run helpers keep reading the pipes of a killed tool whose
    /// pipes another process still holds.
    fn drop(&mut self) {
        if self.home.is_dir()
            && let Err(failure) = run_gpgconf(AgentAction::Kill, &self.home, &self.log)
        {
            self.log.verbose(&format!(
                "could not end the gpg-agent of the harness keyring ({failure})"
            ));
        }
        open_agent_homes().retain(|h| h != &self.home);
        if let Some(root) = &self.root {
            // After the kill: an agent still running would write into its
            // home. The directory's own drop finds nothing left to remove.
            if let Err(left) = remove_keyring_dir(root) {
                self.log.warn(&left);
            }
            open_keyring_roots().retain(|r| r != root);
        }
    }
}

/// How many times the removal of a keyring's directory is tried.
const KEYRING_REMOVAL_TRIES: u32 = 10;

/// The wait between two tries: a gpg-agent told to end keeps its home open
/// for a moment on Windows, where an open file cannot be removed.
const KEYRING_REMOVAL_WAIT: std::time::Duration = std::time::Duration::from_millis(200);

/// Remove `root`, the temporary directory of a keyring, trying again for up
/// to two seconds. The error is the line to print: it names the directory
/// and says a secret key is still in it.
fn remove_keyring_dir(root: &Path) -> Result<(), String> {
    remove_keyring_dir_with(
        root,
        |dir| std::fs::remove_dir_all(dir),
        KEYRING_REMOVAL_WAIT,
    )
}

/// [`remove_keyring_dir`] with the removal and the wait given. A directory
/// already gone counts as removed.
fn remove_keyring_dir_with(
    root: &Path,
    mut remove: impl FnMut(&Path) -> std::io::Result<()>,
    wait: std::time::Duration,
) -> Result<(), String> {
    let mut tries = 0;
    loop {
        tries += 1;
        match remove(root) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) if tries == KEYRING_REMOVAL_TRIES => {
                return Err(format!(
                    "could not remove the signing keyring directory {} after {}: {e}; it holds a \
                     secret key, so delete it by hand",
                    crate::path_util::display_path(root),
                    crate::text::count_noun(tries as usize, "try", "tries"),
                ));
            }
            Err(_) => std::thread::sleep(wait),
        }
    }
}

/// End the gpg-agent of every keyring still open, each kill held to
/// `GPGCONF_LIMIT`, then remove every keyring's temporary directory, so no
/// secret key imported into one stays on disk. It does what the keyrings'
/// destructors do, for an exit that runs none; the agent left the run's
/// process tree at its launch, so ending the run's children does not reach
/// it. A directory that cannot be removed is named on stderr.
pub fn end_open_agents() {
    let homes = std::mem::take(&mut *open_agent_homes());
    for home in homes.iter().filter(|h| h.is_dir()) {
        let mut cmd = Command::new("gpgconf");
        cmd.args([AgentAction::Kill.flag(), "gpg-agent"])
            .env("GNUPGHOME", path_for_subprocess_env(home));
        let _ = crate::run::ending_tool_within(&mut cmd, crate::run::fixed_limit(GPGCONF_LIMIT));
    }
    // After the kills: an agent still running would write into its home.
    for root in std::mem::take(&mut *open_keyring_roots()) {
        if let Err(left) = remove_keyring_dir(&root) {
            eprintln!("warning: {left}");
        }
    }
}

impl EphemeralSigningKeys {
    /// Report through `log` (at verbose) a gpg-agent the drop could not end.
    pub fn log_to(&mut self, log: crate::log::StageLogger) {
        self.agent.log = log;
    }
}

#[cfg(feature = "test-helpers")]
impl EphemeralSigningKeys {
    /// Construct an instance with caller-supplied field values for tests that
    /// exercise downstream env construction without spawning cosign/gpg/openssl.
    /// The backing tempdir is empty — the paths need not exist; consumers only
    /// read the fields.
    pub fn for_test(apk_key_path: Option<PathBuf>) -> Self {
        let tmpdir = tempfile::Builder::new()
            .prefix("agpg-test-")
            .tempdir()
            .expect("for_test: create tempdir");
        Self {
            cosign_key_contents: "TEST-COSIGN-KEY".into(),
            cosign_password: HARNESS_COSIGN_PASSWORD.into(),
            gnupg_home: tmpdir.path().join("gnupg"),
            gpg_fingerprint: "TESTFPR0000000000".into(),
            gpg_key_path: tmpdir.path().join("anodizer-harness.asc"),
            apk_key_path,
            agent: AgentGuard::new(tmpdir.path().join("gnupg")),
            _tmpdir: tmpdir,
        }
    }
}

/// Provision ephemeral cosign + GPG keys. `sde` is the harness's
/// fixed `SOURCE_DATE_EPOCH`; the GPG key's creation timestamp is
/// set to it so subsequent signs at the same epoch can use the key.
/// Returns `Err` when either tool is missing or key generation fails —
/// bailing is preferable to silently skipping sign-stage validation.
pub fn provision_ephemeral_keys(sde: i64) -> Result<EphemeralSigningKeys> {
    let tmpdir = keyring_tempdir().context("harness signing: create tempdir")?;

    let cosign_key_contents = provision_cosign(tmpdir.path())?;
    let (agent, gpg_fingerprint, gpg_key_path) = provision_gpg(&tmpdir, sde)?;
    let apk_key_path = provision_apk(tmpdir.path())?;

    Ok(EphemeralSigningKeys {
        cosign_key_contents,
        cosign_password: HARNESS_COSIGN_PASSWORD.into(),
        gnupg_home: agent.home.clone(),
        gpg_fingerprint,
        gpg_key_path,
        apk_key_path,
        agent,
        _tmpdir: tmpdir,
    })
}

/// A new temporary directory to hold a harness keyring.
fn keyring_tempdir() -> std::io::Result<TempDir> {
    // GNUPGHOME root must stay SHORT — macOS Unix-domain socket paths
    // are capped at 104 chars (`sun_path`), and gpg-agent's
    // `S.gpg-agent.extra` socket name eats ~18 of those. The system
    // temp dir on macOS is `/var/folders/<hash>/T/` (~50 chars) which
    // leaves no room. `/tmp` is universally short on Linux + macOS;
    // Windows uses named pipes (no socket length limit) so the
    // system temp dir is fine there.
    let root: PathBuf = if cfg!(target_os = "macos") || cfg!(target_os = "linux") {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    private(tempfile::Builder::new().prefix("agpg-")).tempdir_in(&root)
}

/// Make the directory `builder` creates readable by its owner alone, from
/// the moment it exists.
fn private<'b, 'a>(
    builder: &'b mut tempfile::Builder<'a, 'a>,
) -> &'b mut tempfile::Builder<'a, 'a> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder
}

/// A new temporary directory only its owner can read, for the files a
/// signer is handed (the bytes to sign, the signature it writes). Removed
/// when the value is dropped.
///
/// # Errors
///
/// The directory cannot be created.
pub fn private_work_dir() -> std::io::Result<TempDir> {
    private(tempfile::Builder::new().prefix("asign-")).tempdir()
}

/// Render `path` as the string handed to gpg's subprocess env vars
/// (`GNUPGHOME`, `GPG_KEY_PATH`) on the host the harness runs on.
///
/// Windows ships gpg in two builds whose accepted path conventions do
/// not overlap, so a single static form cannot satisfy both:
///   * Git-for-Windows' MSYS2 gpg understands only a POSIX drive root
///     (`/c/Users/...`); a leading drive-letter colon (`C:`) is treated
///     as a filename, so gpg anchors it to its CWD and the path doesn't
///     exist.
///   * native Gpg4win understands only the drive-letter form
///     (`C:\` / `C:/`); a `/c/...` path is "No such file or directory".
///
/// Which build is on `PATH` is detected (`gpg_on_path_is_msys`, from
/// `gpg --version`'s `Home:` line) and emit the matching form. The
/// drive-letter forward-slash form is also what native cosign/openssl
/// accept, so it is the correct default for every non-MSYS case.
/// Non-Windows hosts pass the path through verbatim.
pub fn path_for_subprocess_env(path: &Path) -> String {
    let raw = path.to_string_lossy().into_owned();
    if !cfg!(windows) {
        return raw;
    }
    let forward = crate::util::normalize_path_separators(&raw);
    #[cfg(windows)]
    {
        if gpg_on_path_is_msys() {
            return to_msys_drive_form(&forward);
        }
    }
    forward
}

/// Render `path` for a tool that takes a Windows drive-letter path whatever
/// gpg build is on `PATH`: openssl, nfpm and cosign. On Windows it is the
/// drive-letter form with `/` (`C:/Users/x`), which a native build and an
/// MSYS2 build both read; [`path_for_subprocess_env`] gives the MSYS2
/// `/c/Users/x` form when gpg is that build, and a native openssl or nfpm
/// reads that as a missing file. Other hosts get the path as it is.
///
/// ```
/// let p = anodizer_core::harness_signing::path_for_native_tool(std::path::Path::new("keys/apk.pem"));
/// assert!(p.ends_with("apk.pem") && !p.contains('\\'));
/// ```
pub fn path_for_native_tool(path: &Path) -> String {
    let raw = path.to_string_lossy().into_owned();
    if cfg!(windows) {
        crate::util::normalize_path_separators(&raw)
    } else {
        raw
    }
}

/// Rewrite a drive-letter forward-slash path (`C:/Users/x`) into the
/// MSYS2 drive-root form (`/c/Users/x`). Any path without a `<drive>:/`
/// prefix (already-POSIX, UNC, relative) is returned unchanged.
#[cfg(any(windows, test))]
fn to_msys_drive_form(forward: &str) -> String {
    let mut chars = forward.chars();
    match (chars.next(), chars.next(), chars.next()) {
        (Some(drive), Some(':'), Some('/')) if drive.is_ascii_alphabetic() => {
            format!("/{}/{}", drive.to_ascii_lowercase(), chars.as_str())
        }
        _ => forward.to_string(),
    }
}

/// Whether the `gpg` resolved on `PATH` is the MSYS2 (Git-for-Windows)
/// build, which needs POSIX `/c/...` paths rather than drive-letter
/// ones. Decided once and cached: `gpg --version` prints `Home: <dir>`
/// in the build's own convention — MSYS reports a POSIX root
/// (`/c/Users/...`), native Gpg4win reports a drive letter
/// (`C:\Users\...`). A gpg that is absent or whose output can't be
/// parsed defaults to "not MSYS" (the native/drive-letter form);
/// `provision_gpg`'s own `gpg --version` precheck is what reports a
/// genuinely missing gpg with an actionable error.
#[cfg(windows)]
fn gpg_on_path_is_msys() -> bool {
    use std::sync::OnceLock;
    static IS_MSYS: OnceLock<bool> = OnceLock::new();
    *IS_MSYS.get_or_init(|| {
        std::process::Command::new("gpg")
            .arg("--version")
            .recorded_output()
            .ok()
            .and_then(|out| {
                String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .find_map(|line| line.trim().strip_prefix("Home:"))
                    .map(|home| home.trim().starts_with('/'))
            })
            .unwrap_or(false)
    })
}

fn provision_cosign(tmpdir: &Path) -> Result<String> {
    if Command::new("cosign")
        .arg("version")
        .current_dir(crate::path_util::probe_dir())
        .recorded_output()
        .map(|o| !o.status.success())
        .unwrap_or(true)
    {
        bail!(
            "harness signing: `cosign` not on PATH or failed to run. \
             Install cosign (e.g. via `anodizer-action` `install: cosign` \
             or system package manager) or drop `sign` from \
             `anodizer check determinism --stages=`."
        );
    }
    // Use cosign's default `cosign.key` / `cosign.pub` output names —
    // `--output-key-prefix` only exists in cosign 2.x, and chocolatey
    // ships an older version on Windows runners.
    let output = Command::new("cosign")
        .args(["generate-key-pair"])
        .current_dir(tmpdir)
        .env("COSIGN_PASSWORD", HARNESS_COSIGN_PASSWORD)
        .recorded_output()
        .context("harness signing: spawn `cosign generate-key-pair`")?;
    if !output.status.success() {
        bail!(
            "harness signing: cosign generate-key-pair failed ({}):\n{}\n{}",
            crate::text::exit_text(output.status.code()),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let key_path = tmpdir.join("cosign.key");
    let contents = std::fs::read_to_string(&key_path).with_context(|| {
        format!(
            "harness signing: read cosign key at {}",
            crate::path_util::display_path(&key_path)
        )
    })?;
    Ok(contents)
}

/// Generate an ephemeral RSA private key (PEM PKCS#8) for nfpm's apk
/// packager. nfpm RSA-signs apk; the signature is deterministic (no salt /
/// no embedded timestamp), so the signed apk is byte-reproducible.
///
/// Returns `Ok(None)` when `openssl` is missing or key generation fails
/// (best-effort — apk is Linux-only and not every shard builds it). A failure
/// to lock down the generated private key's permissions is a real error and is
/// propagated, never ignored: an ephemeral key must not be left world-readable.
fn provision_apk(tmpdir: &Path) -> Result<Option<PathBuf>> {
    let key_path = tmpdir.join("apk-harness.pem");
    // Best-effort, NOT bail-on-failure (unlike provision_cosign/provision_gpg):
    // apk is a Linux-only format and not every determinism shard builds it, so
    // a missing `openssl` must NOT fail provisioning — bailing here would break
    // the macos/windows shards that pass today without any apk key.
    //
    // `genpkey` (not `genrsa`) is chosen deliberately so the key is always
    // PKCS#8 (`BEGIN PRIVATE KEY`) across openssl versions. `genrsa` emits
    // PKCS#1 on openssl 1.x/LibreSSL and PKCS#8 on 3.x; a format nfpm's apk
    // packager rejects would — because provisioning is best-effort — silently
    // leave apk unsigned in-harness, re-opening the signed-path blindspot.
    let ok = Command::new("openssl")
        .args([
            "genpkey",
            "-algorithm",
            "RSA",
            "-pkeyopt",
            "rsa_keygen_bits:2048",
            "-out",
        ])
        .arg(&key_path)
        // `status()` would otherwise hand the child THIS process's stdin.
        // `openssl genpkey` reads none, but a stub standing in for it during a
        // harness test can, and a child waiting on a stdin nobody closes hangs
        // the run.
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .recorded_status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        return Ok(None);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(&key_path).with_context(|| {
            format!(
                "harness signing: stat ephemeral apk key {}",
                crate::path_util::display_path(&key_path)
            )
        })?;
        let mut perms = meta.permissions();
        perms.set_mode(0o600);
        std::fs::set_permissions(&key_path, perms).with_context(|| {
            format!(
                "harness signing: restrict permissions on ephemeral apk key {}",
                crate::path_util::display_path(&key_path)
            )
        })?;
    }
    Ok(Some(key_path))
}

/// Create `<tmpdir>/gnupg` as a GnuPG home that signs without a terminal,
/// and return the guard that ends its gpg-agent and removes `tmpdir`.
/// `what` opens every error. The directory is taken as the [`TempDir`]
/// that owns it, since the guard removes it whole.
fn new_gnupg_home(tmpdir: &TempDir, what: &str) -> Result<AgentGuard> {
    let gnupg_home = tmpdir.path().join("gnupg");
    #[cfg_attr(not(unix), allow(unused_mut, reason = "only Unix sets a mode"))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        // gpg refuses a home others can read, and the mode is set at the
        // creation so the home is never open to them.
        builder.mode(0o700);
    }
    builder
        .create(&gnupg_home)
        .with_context(|| format!("{what}: create GNUPGHOME"))?;
    let agent = AgentGuard::owning(gnupg_home.clone(), tmpdir.path());

    // A fresh GNUPGHOME on a macOS runner fails with `agent_genkey failed: No
    // agent running` unless the agent it starts accepts loopback pinentry,
    // and a secret key imported here is unlocked through the same pragma.
    std::fs::write(
        gnupg_home.join("gpg-agent.conf"),
        "allow-loopback-pinentry\n",
    )
    .with_context(|| format!("{what}: write gpg-agent.conf"))?;
    std::fs::write(gnupg_home.join("gpg.conf"), "pinentry-mode loopback\n")
        .with_context(|| format!("{what}: write gpg.conf"))?;
    Ok(agent)
}

/// A temporary GnuPG home for one run's signing keys. Dropping it ends the
/// home's gpg-agent and removes the directory with every key imported into
/// it; an exit that runs no destructor ends the agent through
/// [`end_open_agents`].
///
/// ```no_run
/// # fn main() -> anyhow::Result<()> {
/// let keyring = anodizer_core::harness_signing::TempKeyring::create("package-sign")?;
/// let mut gpg = std::process::Command::new("gpg");
/// // The gpg on PATH reads the home in its own path form.
/// gpg.arg("--homedir")
///     .arg(anodizer_core::harness_signing::path_for_subprocess_env(keyring.home()))
///     .args(["--batch", "--import", "release.asc"]);
/// # Ok(()) }
/// ```
pub struct TempKeyring {
    /// Declared before `tmpdir` so the agent is ended while its home exists.
    agent: AgentGuard,
    _tmpdir: TempDir,
}

impl TempKeyring {
    /// Create an empty home that accepts a passphrase without a terminal.
    /// `what` opens every error (`package-sign: create GNUPGHOME`).
    ///
    /// # Errors
    ///
    /// The temporary directory or one of its files cannot be written.
    pub fn create(what: &str) -> Result<Self> {
        let tmpdir = keyring_tempdir().with_context(|| format!("{what}: create tempdir"))?;
        let agent = new_gnupg_home(&tmpdir, what)?;
        Ok(Self {
            agent,
            _tmpdir: tmpdir,
        })
    }

    /// The GnuPG home. Hand it to `gpg --homedir` through
    /// [`path_for_subprocess_env`], the form the gpg on `PATH` reads.
    pub fn home(&self) -> &Path {
        &self.agent.home
    }

    /// Report through `log` (at verbose) a gpg-agent the drop could not end.
    pub fn log_to(&mut self, log: crate::log::StageLogger) {
        self.agent.log = log;
    }
}

fn provision_gpg(tmpdir: &TempDir, sde: i64) -> Result<(AgentGuard, String, PathBuf)> {
    if Command::new("gpg")
        .arg("--version")
        .current_dir(crate::path_util::probe_dir())
        .recorded_output()
        .map(|o| !o.status.success())
        .unwrap_or(true)
    {
        bail!(
            "harness signing: `gpg` not on PATH or failed to run. \
             Install GnuPG (e.g. apt-get install gnupg, brew install gpg, \
             choco install gnupg) or drop `sign` from \
             `anodizer check determinism --stages=`."
        );
    }

    let agent = new_gnupg_home(tmpdir, "harness signing")?;
    let gnupg_home = agent.home.clone();

    // Explicitly launch the agent before keygen so the socket exists
    // by the time `gpg --gen-key` attempts to talk to it.
    // A launch that fails shows up as the keygen's own error below.
    let _ = run_gpgconf(
        AgentAction::Launch,
        &gnupg_home,
        &crate::log::StageLogger::new("harness-signing", crate::log::Verbosity::Quiet),
    );

    let creation_dt = chrono::DateTime::<chrono::Utc>::from_timestamp(sde, 0)
        .ok_or_else(|| anyhow::anyhow!("harness signing: SDE {} out of range", sde))?;
    let creation_str = creation_dt.format("%Y%m%dT%H%M%S").to_string();
    let batch_path = tmpdir.path().join("gen-key.batch");
    let batch_config = HARNESS_GPG_BATCH_TEMPLATE.replace("{creation}", &creation_str);
    std::fs::write(&batch_path, &batch_config)
        .context("harness signing: write gpg batch-key-gen config")?;

    let gen_out = Command::new("gpg")
        .args(["--batch", "--gen-key"])
        .arg(path_for_subprocess_env(&batch_path))
        .env("GNUPGHOME", path_for_subprocess_env(&gnupg_home))
        .recorded_output()
        .context("harness signing: spawn `gpg --batch --gen-key`")?;
    if !gen_out.status.success() {
        bail!(
            "harness signing: gpg --gen-key failed ({}):\n{}\n{}",
            crate::text::exit_text(gen_out.status.code()),
            String::from_utf8_lossy(&gen_out.stdout),
            String::from_utf8_lossy(&gen_out.stderr)
        );
    }

    let list_out = Command::new("gpg")
        .args(["--list-secret-keys", "--with-colons"])
        .env("GNUPGHOME", path_for_subprocess_env(&gnupg_home))
        .recorded_output()
        .context("harness signing: spawn `gpg --list-secret-keys`")?;
    if !list_out.status.success() {
        bail!(
            "harness signing: gpg --list-secret-keys failed ({}):\n{}",
            crate::text::exit_text(list_out.status.code()),
            String::from_utf8_lossy(&list_out.stderr)
        );
    }
    let stdout = String::from_utf8_lossy(&list_out.stdout);
    let fingerprint = parse_fingerprint(&stdout).ok_or_else(|| {
        anyhow::anyhow!(
            "harness signing: could not parse gpg --list-secret-keys --with-colons output:\n{}",
            stdout
        )
    })?;

    let gpg_key_path = tmpdir.path().join("anodizer-harness.asc");
    let export_out = Command::new("gpg")
        .args(["--batch", "--armor", "--export-secret-keys", &fingerprint])
        .env("GNUPGHOME", path_for_subprocess_env(&gnupg_home))
        .recorded_output()
        .context("harness signing: spawn `gpg --export-secret-keys`")?;
    if !export_out.status.success() {
        bail!(
            "harness signing: gpg --export-secret-keys failed ({}):\n{}",
            crate::text::exit_text(export_out.status.code()),
            String::from_utf8_lossy(&export_out.stderr)
        );
    }
    std::fs::write(&gpg_key_path, &export_out.stdout).with_context(|| {
        format!(
            "harness signing: write exported secret key to {}",
            crate::path_util::display_path(&gpg_key_path)
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&gpg_key_path)
            .context("harness signing: stat exported key")?
            .permissions();
        perms.set_mode(0o600);
        std::fs::set_permissions(&gpg_key_path, perms)
            .context("harness signing: chmod 0600 exported key")?;
    }

    Ok((agent, fingerprint, gpg_key_path))
}

/// Pull the full fingerprint out of `gpg --list-secret-keys --with-colons`.
/// `fpr:` records carry the fingerprint in field 9 (0-indexed).
fn parse_fingerprint(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("fpr:") {
            let fields: Vec<&str> = rest.split(':').collect();
            if let Some(fpr) = fields.get(8)
                && fpr.len() >= 16
            {
                return Some(fpr.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_keyring_directory_is_removed_again_until_it_goes_and_named_when_it_stays() {
        let root = Path::new("/tmp/agpg-example");
        let denied = || std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let no_wait = std::time::Duration::ZERO;

        // Held open for two tries, as an agent still ending holds it.
        let mut tries = 0;
        let removed = remove_keyring_dir_with(
            root,
            |dir| {
                assert_eq!(dir, root);
                tries += 1;
                if tries < 3 { Err(denied()) } else { Ok(()) }
            },
            no_wait,
        );
        assert_eq!((removed, tries), (Ok(()), 3));

        // Gone already: nothing to report.
        let mut tries = 0;
        let removed = remove_keyring_dir_with(
            root,
            |_| {
                tries += 1;
                Err(std::io::Error::from(std::io::ErrorKind::NotFound))
            },
            no_wait,
        );
        assert_eq!((removed, tries), (Ok(()), 1));

        // Never removable: every try is made and the line names the
        // directory and what is in it.
        let mut tries = 0;
        let left = remove_keyring_dir_with(
            root,
            |_| {
                tries += 1;
                Err(denied())
            },
            no_wait,
        )
        .unwrap_err();
        assert_eq!(tries, KEYRING_REMOVAL_TRIES);
        assert_eq!(
            left,
            format!(
                "could not remove the signing keyring directory /tmp/agpg-example after 10 \
                 tries: {}; it holds a secret key, so delete it by hand",
                denied()
            )
        );
    }

    #[test]
    #[serial_test::serial(path_env)]
    fn dropping_a_keyring_removes_its_directory_and_the_exit_path_removes_an_open_one() {
        let keyring = TempKeyring::create("test").unwrap();
        let root = keyring.home().parent().unwrap().to_path_buf();
        std::fs::write(keyring.home().join("secret.key"), "key").unwrap();
        assert!(open_keyring_roots().contains(&root));
        drop(keyring);
        assert!(!root.exists(), "the drop left {}", root.display());
        assert!(!open_keyring_roots().contains(&root));

        let tmp = keyring_tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        std::fs::write(root.join("secret.key"), "key").unwrap();
        assert_eq!(remove_keyring_dir(&root), Ok(()));
        assert!(!root.exists());
    }

    #[test]
    fn parse_fingerprint_extracts_full_fpr() {
        let sample = "sec:u:255:22:ABCDEF1234567890ABCDEF1234567890ABCDEF12:1730000000:::u:::scESC:::+:::ed25519:::0:\nfpr:::::::::ABCDEF1234567890ABCDEF1234567890ABCDEF12:\n";
        assert_eq!(
            parse_fingerprint(sample).as_deref(),
            Some("ABCDEF1234567890ABCDEF1234567890ABCDEF12")
        );
    }

    #[test]
    fn parse_fingerprint_none_when_no_fpr_record() {
        assert!(parse_fingerprint("sec:u:255:22::1730000000:::u::\n").is_none());
    }

    #[test]
    fn parse_fingerprint_skips_short_fpr_field() {
        assert!(parse_fingerprint("fpr:::::::::ABCD:\n").is_none());
    }

    /// The agent of `home` gives its pid without being started for the
    /// question. `gpg-connect-agent` exits 0 when no agent runs, so only the
    /// pid line tells.
    fn agent_answers(home: &Path) -> bool {
        crate::tool_detect::command("gpg-connect-agent")
            .args(["--no-autostart", "GETINFO pid", "/bye"])
            .env("GNUPGHOME", path_for_subprocess_env(home))
            .stdin(std::process::Stdio::null())
            .output()
            .is_ok_and(|out| {
                String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .any(|l| l.starts_with("D "))
            })
    }

    /// The agent `gpgconf --launch` starts outlives the bounded launch, and
    /// the kill the keys' drop runs ends it. Needs a real gpg on PATH.
    #[test]
    #[serial_test::serial(path_env)]
    fn the_launched_agent_outlives_the_launch_and_the_keys_drop_ends_it() {
        if !matches!(
            crate::tool_detect::runs("gpgconf"),
            crate::tool_detect::ToolProbe::Available
        ) {
            eprintln!("skipping: no gpgconf on PATH");
            return;
        }
        // The production location, so the agent's socket path stays under
        // the macOS limit.
        let tmp = keyring_tempdir().unwrap();
        let home = tmp.path().join("gnupg");
        std::fs::create_dir(&home).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // exec-writer-ok: a GNUPGHOME directory gpg refuses unless private
            std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let quiet = crate::log::StageLogger::new("test", crate::log::Verbosity::Quiet);
        let agent = AgentGuard::new(home.clone());
        let started = std::time::Instant::now();
        run_gpgconf(AgentAction::Launch, &home, &quiet).expect("gpgconf --launch");
        let took = started.elapsed();
        let alive = agent_answers(&home);
        drop(EphemeralSigningKeys {
            cosign_key_contents: String::new(),
            cosign_password: String::new(),
            gnupg_home: home.clone(),
            gpg_fingerprint: String::new(),
            gpg_key_path: tmp.path().join("unused.asc"),
            apk_key_path: None,
            agent,
            _tmpdir: tempfile::tempdir().unwrap(),
        });
        // The agent ends after it answers the kill, so it may still answer
        // for a moment.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let gone = loop {
            if !agent_answers(&home) {
                break true;
            }
            if std::time::Instant::now() > deadline {
                break false;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        };
        eprintln!("launch took {took:?}, alive after launch {alive}, gone after drop {gone}");
        assert!(alive, "the agent did not outlive the launch");
        assert!(gone, "the drop left the agent running");
        // An agent holding gpgconf's pipes would keep the launch waiting 3 s,
        // the time the run helpers give a finished tool's pipes to close.
        assert!(
            took < std::time::Duration::from_secs(3),
            "the launch waited {took:?}"
        );
    }

    /// An exit that runs no destructor (Ctrl+C, `--timeout`) ends a launched
    /// agent through the exit path's [`end_open_agents`], run from a thread
    /// holding the spawn gate as it is there. Needs a real gpg on PATH.
    #[test]
    #[serial_test::serial(path_env)]
    fn the_exit_path_ends_a_launched_agent() {
        if !matches!(
            crate::tool_detect::runs("gpgconf"),
            crate::tool_detect::ToolProbe::Available
        ) {
            eprintln!("skipping: no gpgconf on PATH");
            return;
        }
        let tmp = keyring_tempdir().unwrap();
        let home = tmp.path().join("gnupg");
        std::fs::create_dir(&home).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // exec-writer-ok: a GNUPGHOME directory gpg refuses unless private
            std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let quiet = crate::log::StageLogger::new("test", crate::log::Verbosity::Quiet);
        let agent = AgentGuard::new(home.clone());
        run_gpgconf(AgentAction::Launch, &home, &quiet).expect("gpgconf --launch");
        let alive = agent_answers(&home);
        crate::run::on_a_thread_holding_the_spawn_gate_for_good(end_open_agents);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let gone = loop {
            if !agent_answers(&home) {
                break true;
            }
            if std::time::Instant::now() > deadline {
                break false;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        };
        let still_open = open_agent_homes().contains(&home);
        drop(agent);
        eprintln!("alive after launch {alive}, gone after the exit path {gone}");
        assert!(alive, "the agent did not outlive the launch");
        assert!(gone, "the exit path left the agent running");
        assert!(!still_open, "the exit path kept the home open");
    }
}

#[cfg(all(test, unix))]
mod provision_tests {
    use super::*;
    use crate::test_helpers::fake_tool::FakeToolDir;

    const FAKE_FPR: &str = "ABCDEF1234567890ABCDEF1234567890ABCDEF12";

    /// Run the provisioner expecting failure; returns the full anyhow chain.
    /// (A `Debug` bound on [`EphemeralSigningKeys`] is deliberately avoided —
    /// it would let the cosign private key reach debug logs.)
    fn provision_err(sde: i64) -> String {
        match provision_ephemeral_keys(sde) {
            Ok(_) => panic!("expected provisioning to fail"),
            Err(e) => format!("{e:#}"),
        }
    }

    /// `cosign` stub: succeeds on `version` and writes the keypair files
    /// (into its CWD — the provision tempdir) on `generate-key-pair`.
    fn stub_cosign_ok(tools: &FakeToolDir) {
        tools
            .tool("cosign")
            .script(
                "case \"$1\" in\n\
                 version) exit 0 ;;\n\
                 generate-key-pair)\n\
                   printf '%s' 'FAKE-ENCRYPTED-COSIGN-PEM' > cosign.key\n\
                   printf '%s' 'FAKE-COSIGN-PUB' > cosign.pub\n\
                   exit 0 ;;\n\
                 *) exit 1 ;;\n\
                 esac",
            )
            .install();
    }

    /// `openssl` stub: writes a fake PEM to the `-out` path and exits 0,
    /// so the apk provisioner's success path runs without a real openssl.
    fn stub_openssl_ok(tools: &FakeToolDir) {
        tools
            .tool("openssl")
            .script(
                "out=\"\"\n\
                 while [ $# -gt 0 ]; do\n\
                   if [ \"$1\" = '-out' ]; then out=\"$2\"; shift; fi\n\
                   shift\n\
                 done\n\
                 if [ -n \"$out\" ]; then printf '%s' '-----BEGIN PRIVATE KEY-----\\nFAKE\\n-----END PRIVATE KEY-----\\n' > \"$out\"; fi\n\
                 exit 0",
            )
            .install();
    }

    /// `gpg` stub covering the four argv shapes the provisioner issues:
    /// `--version`, `--batch --gen-key <file>`, `--list-secret-keys
    /// --with-colons`, `--batch --armor --export-secret-keys <fpr>`.
    fn stub_gpg_ok(tools: &FakeToolDir) {
        tools
            .tool("gpg")
            .script(format!(
                "if [ \"$1\" = '--version' ]; then exit 0; fi\n\
                 if [ \"$1\" = '--list-secret-keys' ]; then printf 'fpr:::::::::{FAKE_FPR}:\\n'; exit 0; fi\n\
                 if [ \"$2\" = '--gen-key' ]; then exit 0; fi\n\
                 if [ \"$2\" = '--armor' ]; then printf 'FAKE-ARMORED-SECRET-KEY\\n'; exit 0; fi\n\
                 exit 9"
            ))
            .install();
        tools.tool("gpgconf").install();
    }

    /// Dropping the keys ends the gpg-agent of their keyring, named by its
    /// home, while the home still exists.
    #[test]
    #[serial_test::serial(path_env)]
    fn dropping_the_keys_ends_the_agent_of_their_keyring() {
        let tools = FakeToolDir::new();
        stub_cosign_ok(&tools);
        stub_gpg_ok(&tools);
        stub_openssl_ok(&tools);
        let record = tempfile::tempdir().unwrap();
        let calls = recording_gpgconf(&tools, record.path());
        let _g = tools.activate();

        let keys = provision_ephemeral_keys(1735689600).expect("provision succeeds");
        let home = path_for_subprocess_env(&keys.gnupg_home);
        drop(keys);

        let lines = std::fs::read_to_string(&calls).unwrap();
        assert_eq!(
            lines.lines().last(),
            Some(format!("--kill gpg-agent {home}").as_str()),
            "{lines}"
        );
    }

    /// A `gpgconf` stub that appends its argv and `GNUPGHOME` to a file of
    /// `record` while that home exists, returning the file.
    fn recording_gpgconf(tools: &FakeToolDir, record: &Path) -> PathBuf {
        let calls = record.join("gpgconf-calls");
        tools
            .tool("gpgconf")
            .script(format!(
                "if [ -d \"$GNUPGHOME\" ]; then printf '%s %s\\n' \"$*\" \"$GNUPGHOME\" >> '{}'; fi",
                calls.display()
            ))
            .install();
        calls
    }

    /// A key generation that fails after the agent's launch ends that agent
    /// before the home is removed, and leaves no home for the exit path.
    #[test]
    #[serial_test::serial(path_env)]
    fn a_keygen_failing_after_the_launch_ends_the_agent() {
        let tools = FakeToolDir::new();
        stub_cosign_ok(&tools);
        tools
            .tool("gpg")
            .script("if [ \"$1\" = '--version' ]; then exit 0; fi\nexit 9")
            .install();
        let record = tempfile::tempdir().unwrap();
        let calls = recording_gpgconf(&tools, record.path());
        let _g = tools.activate();

        let err = provision_err(1735689600);
        assert!(err.contains("gpg --gen-key failed"), "{err}");
        let lines = std::fs::read_to_string(&calls).unwrap();
        let verbs: Vec<&str> = lines
            .lines()
            .map(|l| l.split_whitespace().next().unwrap_or(""))
            .collect();
        assert_eq!(verbs, ["--launch", "--kill"], "{lines}");
        let home = lines.lines().last().unwrap().rsplit(' ').next().unwrap();
        assert!(
            !open_agent_homes()
                .iter()
                .any(|h| path_for_subprocess_env(h) == home),
            "the failed provisioning left its home for the exit path"
        );
    }

    /// A signer's work directory is closed to other users from its creation.
    #[cfg(unix)]
    #[test]
    fn a_work_directory_is_readable_by_its_owner_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = private_work_dir().unwrap();
        let mode = std::fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }

    /// The exit path, which runs no destructor, removes the directory of a
    /// keyring still open, so a secret key imported into it does not stay on
    /// disk after Ctrl+C, SIGTERM or `--timeout`.
    #[test]
    #[serial_test::serial(path_env)]
    fn the_exit_path_removes_an_open_keyring_and_the_secret_key_in_it() {
        let tools = FakeToolDir::new();
        let record = tempfile::tempdir().unwrap();
        let calls = recording_gpgconf(&tools, record.path());
        let _g = tools.activate();
        let keyring = TempKeyring::create("package-sign").unwrap();
        let home = keyring.home().to_path_buf();
        let root = home.parent().unwrap().to_path_buf();
        #[cfg(unix)]
        for dir in [&root, &home] {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{} is open to others", dir.display());
        }
        let secret = home.join("private-keys-v1.d").join("release.key");
        std::fs::create_dir(secret.parent().unwrap()).unwrap();
        std::fs::write(&secret, "secret key material").unwrap();
        assert!(open_keyring_roots().contains(&root));

        crate::run::on_a_thread_holding_the_spawn_gate_for_good(end_open_agents);

        assert!(
            !secret.exists(),
            "the exit path left the secret key on disk"
        );
        assert!(!root.exists(), "the exit path left the keyring directory");
        assert!(open_keyring_roots().is_empty());
        // The agent is asked to end while its home still exists.
        assert_eq!(
            std::fs::read_to_string(&calls).unwrap().trim_end(),
            format!("--kill gpg-agent {}", path_for_subprocess_env(&home)),
        );
        drop(keyring);

        // A keyring dropped in the ordinary way leaves nothing for the exit path.
        let keyring = TempKeyring::create("package-sign").unwrap();
        let root = keyring.home().parent().unwrap().to_path_buf();
        drop(keyring);
        assert!(!root.exists());
        assert!(open_keyring_roots().is_empty());
    }

    /// The exit path, which runs no destructor, ends the agent of a keyring
    /// still open, from the thread holding the spawn gate as it does there.
    #[test]
    #[serial_test::serial(path_env)]
    fn the_exit_path_ends_the_agent_of_an_open_keyring() {
        let tools = FakeToolDir::new();
        let record = tempfile::tempdir().unwrap();
        let calls = recording_gpgconf(&tools, record.path());
        let _g = tools.activate();
        let home = tempfile::tempdir().unwrap();
        let agent = AgentGuard::new(home.path().to_path_buf());

        crate::run::on_a_thread_holding_the_spawn_gate_for_good(end_open_agents);

        let lines = std::fs::read_to_string(&calls).unwrap();
        assert_eq!(
            lines.trim_end(),
            format!("--kill gpg-agent {}", path_for_subprocess_env(home.path())),
        );
        assert!(open_agent_homes().is_empty());
        drop(agent);
        let exit_path = include_str!("run/process_tree.rs");
        let body = &exit_path[exit_path
            .find("pub fn end_children_and_restore_console()")
            .unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(
            body.contains("crate::harness_signing::end_open_agents();"),
            "the exit path no longer ends the open agents"
        );
    }

    /// A gpgconf that never exits holds up the launch and the drop only for
    /// their limit: both return and the run goes on.
    #[test]
    #[serial_test::serial(path_env)]
    fn the_drop_returns_when_gpgconf_never_exits() {
        let tools = FakeToolDir::new();
        stub_cosign_ok(&tools);
        stub_gpg_ok(&tools);
        stub_openssl_ok(&tools);
        tools
            .tool("gpgconf")
            .script("while :; do sleep 1; done")
            .install();
        let _g = tools.activate();

        let _short = crate::run::shorten_fixed_limits(std::time::Duration::from_millis(300));
        let keys = provision_ephemeral_keys(1735689600).expect("provision succeeds");
        let started = std::time::Instant::now();
        drop(keys);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "the drop waited {:?} for a gpgconf that never exits",
            started.elapsed()
        );
    }

    #[test]
    #[serial_test::serial(path_env)]
    fn provision_happy_path_yields_keys_and_config() {
        let tools = FakeToolDir::new();
        stub_cosign_ok(&tools);
        stub_gpg_ok(&tools);
        stub_openssl_ok(&tools);
        let _g = tools.activate();

        // 2025-01-01T00:00:00Z
        let keys = provision_ephemeral_keys(1735689600).expect("provision succeeds");

        assert_eq!(keys.cosign_key_contents, "FAKE-ENCRYPTED-COSIGN-PEM");
        assert_eq!(keys.cosign_password, "anodizer-harness");
        assert_eq!(keys.gpg_fingerprint, FAKE_FPR);
        let apk_key = keys
            .apk_key_path
            .as_ref()
            .expect("openssl stub yields an apk key path");
        assert!(apk_key.is_file(), "apk key file must exist");
        assert_eq!(
            std::fs::read_to_string(&keys.gpg_key_path).unwrap(),
            "FAKE-ARMORED-SECRET-KEY\n"
        );
        assert!(keys.gnupg_home.is_dir());
        assert_eq!(
            std::fs::read_to_string(keys.gnupg_home.join("gpg-agent.conf")).unwrap(),
            "allow-loopback-pinentry\n"
        );
        assert_eq!(
            std::fs::read_to_string(keys.gnupg_home.join("gpg.conf")).unwrap(),
            "pinentry-mode loopback\n"
        );
        {
            use std::os::unix::fs::PermissionsExt;
            let home_mode = std::fs::metadata(&keys.gnupg_home)
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(home_mode & 0o777, 0o700, "GNUPGHOME must be 0700");
            let key_mode = std::fs::metadata(&keys.gpg_key_path)
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(key_mode & 0o777, 0o600, "exported key must be 0600");
        }

        let cosign_calls = tools.calls("cosign");
        assert_eq!(cosign_calls[0], vec!["version"]);
        assert_eq!(cosign_calls[1], vec!["generate-key-pair"]);

        let gpg_calls = tools.calls("gpg");
        assert_eq!(gpg_calls[0], vec!["--version"]);
        assert_eq!(gpg_calls[1][..2], ["--batch", "--gen-key"]);
        // The batch file handed to gen-key sets the key's creation time to
        // the SDE so faked-system-time signs see a usable key.
        let batch = std::fs::read_to_string(&gpg_calls[1][2]).unwrap();
        assert!(batch.contains("Creation-Date: 20250101T000000"), "{batch}");
        assert!(batch.contains("Key-Curve: ed25519"), "{batch}");
        assert!(batch.contains("%no-protection"), "{batch}");
        assert_eq!(gpg_calls[2], vec!["--list-secret-keys", "--with-colons"]);
        assert_eq!(
            gpg_calls[3],
            vec!["--batch", "--armor", "--export-secret-keys", FAKE_FPR]
        );
    }

    /// apk provisioning is best-effort: an unavailable `openssl` must NOT bail
    /// the whole provisioner (apk is Linux-only and not every shard builds it).
    /// Provisioning still succeeds and yields `apk_key_path == None`. A
    /// failing stub stands in for "openssl unavailable" — the fake PATH
    /// prepends but does not replace the host PATH, so a stub (shadowing any
    /// real host openssl) is required to drive the unavailable branch
    /// deterministically.
    #[test]
    #[serial_test::serial(path_env)]
    fn provision_succeeds_without_openssl_yielding_no_apk_key() {
        let tools = FakeToolDir::new();
        stub_cosign_ok(&tools);
        stub_gpg_ok(&tools);
        tools.tool("openssl").exit(1).install();
        let _g = tools.activate();

        let keys = provision_ephemeral_keys(1735689600)
            .expect("provision must succeed even when openssl fails");
        assert!(
            keys.apk_key_path.is_none(),
            "apk_key_path must be None when openssl is unavailable"
        );
    }

    #[test]
    #[serial_test::serial(path_env)]
    fn provision_bails_when_cosign_unavailable() {
        let tools = FakeToolDir::new();
        // `cosign version` failing is treated the same as cosign missing.
        tools.tool("cosign").exit(1).install();
        stub_gpg_ok(&tools);
        let _g = tools.activate();

        let err = provision_err(0);
        assert!(
            err.contains("`cosign` not on PATH or failed to run"),
            "{err}"
        );
        assert!(err.contains("Install cosign"), "{err}");
    }

    #[test]
    #[serial_test::serial(path_env)]
    fn provision_bails_when_cosign_keygen_fails() {
        let tools = FakeToolDir::new();
        tools
            .tool("cosign")
            .script(
                "case \"$1\" in\n\
                 version) exit 0 ;;\n\
                 *) echo 'keygen exploded' 1>&2; exit 3 ;;\n\
                 esac",
            )
            .install();
        stub_gpg_ok(&tools);
        let _g = tools.activate();

        let err = provision_err(0);
        assert!(err.contains("cosign generate-key-pair failed"), "{err}");
        assert!(err.contains("keygen exploded"), "{err}");
    }

    #[test]
    #[serial_test::serial(path_env)]
    fn provision_bails_when_cosign_key_file_missing() {
        let tools = FakeToolDir::new();
        // generate-key-pair "succeeds" but writes no cosign.key.
        tools.tool("cosign").install();
        stub_gpg_ok(&tools);
        let _g = tools.activate();

        let err = provision_err(0);
        assert!(err.contains("read cosign key"), "{err}");
    }

    #[test]
    #[serial_test::serial(path_env)]
    fn provision_bails_when_gpg_unavailable() {
        let tools = FakeToolDir::new();
        stub_cosign_ok(&tools);
        tools.tool("gpg").exit(1).install();
        tools.tool("gpgconf").install();
        let _g = tools.activate();

        let err = provision_err(0);
        assert!(err.contains("`gpg` not on PATH or failed to run"), "{err}");
        assert!(err.contains("Install GnuPG"), "{err}");
    }

    #[test]
    #[serial_test::serial(path_env)]
    fn provision_bails_on_out_of_range_sde() {
        let tools = FakeToolDir::new();
        stub_cosign_ok(&tools);
        stub_gpg_ok(&tools);
        let _g = tools.activate();

        let err = provision_err(i64::MAX);
        assert!(err.contains("out of range"), "{err}");
    }

    #[test]
    #[serial_test::serial(path_env)]
    fn provision_bails_when_gen_key_fails() {
        let tools = FakeToolDir::new();
        stub_cosign_ok(&tools);
        tools
            .tool("gpg")
            .script(
                "if [ \"$1\" = '--version' ]; then exit 0; fi\n\
                 echo 'agent_genkey failed' 1>&2; exit 2",
            )
            .install();
        tools.tool("gpgconf").install();
        let _g = tools.activate();

        let err = provision_err(0);
        assert!(err.contains("gpg --gen-key failed"), "{err}");
        assert!(err.contains("agent_genkey failed"), "{err}");
    }

    #[test]
    #[serial_test::serial(path_env)]
    fn provision_bails_when_list_secret_keys_fails() {
        let tools = FakeToolDir::new();
        stub_cosign_ok(&tools);
        tools
            .tool("gpg")
            .script(
                "if [ \"$1\" = '--version' ]; then exit 0; fi\n\
                 if [ \"$2\" = '--gen-key' ]; then exit 0; fi\n\
                 if [ \"$1\" = '--list-secret-keys' ]; then echo 'keyring locked' 1>&2; exit 2; fi\n\
                 exit 9",
            )
            .install();
        tools.tool("gpgconf").install();
        let _g = tools.activate();

        let err = provision_err(0);
        assert!(err.contains("gpg --list-secret-keys failed"), "{err}");
        assert!(err.contains("keyring locked"), "{err}");
    }

    #[test]
    #[serial_test::serial(path_env)]
    fn provision_bails_when_fingerprint_unparseable() {
        let tools = FakeToolDir::new();
        stub_cosign_ok(&tools);
        tools
            .tool("gpg")
            .script(
                "if [ \"$1\" = '--version' ]; then exit 0; fi\n\
                 if [ \"$2\" = '--gen-key' ]; then exit 0; fi\n\
                 if [ \"$1\" = '--list-secret-keys' ]; then printf 'sec:u:255:22::0:::u::\\n'; exit 0; fi\n\
                 exit 9",
            )
            .install();
        tools.tool("gpgconf").install();
        let _g = tools.activate();

        let err = provision_err(0);
        assert!(
            err.contains("could not parse gpg --list-secret-keys"),
            "{err}"
        );
    }

    #[test]
    #[serial_test::serial(path_env)]
    fn provision_bails_when_export_fails() {
        let tools = FakeToolDir::new();
        stub_cosign_ok(&tools);
        tools
            .tool("gpg")
            .script(format!(
                "if [ \"$1\" = '--version' ]; then exit 0; fi\n\
                 if [ \"$2\" = '--gen-key' ]; then exit 0; fi\n\
                 if [ \"$1\" = '--list-secret-keys' ]; then printf 'fpr:::::::::{FAKE_FPR}:\\n'; exit 0; fi\n\
                 if [ \"$2\" = '--armor' ]; then echo 'export denied' 1>&2; exit 2; fi\n\
                 exit 9"
            ))
            .install();
        tools.tool("gpgconf").install();
        let _g = tools.activate();

        let err = provision_err(0);
        assert!(err.contains("gpg --export-secret-keys failed"), "{err}");
        assert!(err.contains("export denied"), "{err}");
    }
}

#[cfg(test)]
mod path_tests {
    use super::{path_for_subprocess_env, to_msys_drive_form};
    use std::path::Path;

    #[test]
    fn unix_path_passes_through() {
        // Even compiled on a Windows host, /tmp-style input has no drive
        // letter to transform and returns unchanged content.
        let out = path_for_subprocess_env(Path::new("/tmp/foo/bar"));
        assert_eq!(out, "/tmp/foo/bar");
    }

    #[test]
    fn msys_drive_form_rewrites_drive_root() {
        // Pure transform (flavor-independent): drive-letter forward-slash
        // input becomes the MSYS2 `/c/...` root with a lowercased drive.
        assert_eq!(
            to_msys_drive_form("C:/Users/RUNNER~1/AppData/Local/Temp/agpg-x"),
            "/c/Users/RUNNER~1/AppData/Local/Temp/agpg-x"
        );
        assert_eq!(to_msys_drive_form("D:/foo"), "/d/foo");
    }

    /// A gpg home is handed to gpg and gpgconf in the form the gpg on
    /// `PATH` reads: every `--homedir` argument in the workspace, production
    /// and test alike, is followed by [`path_for_subprocess_env`] or the
    /// test helper built on it, and no `GNUPGHOME` is set from a path
    /// expression on its own line. The gpg of Git for Windows reads
    /// `C:\…` as a file name under its working directory.
    #[test]
    fn every_gpg_home_a_source_names_is_spelled_for_the_gpg_on_path() {
        const SPELLED: [&str; 2] = ["path_for_subprocess_env(", "gpg_path("];
        let homedir = concat!(".arg(\"--home", "dir\")");
        let gnupghome = concat!(".env(\"GNUPG", "HOME\",");
        let mut found = Vec::new();
        let mut seen = 0;
        for path in crate::test_helpers::test_sources::workspace_sources() {
            let text = std::fs::read_to_string(&path).unwrap();
            let name = crate::path_util::slash_display(&path);
            for (at, _) in text.match_indices(homedir) {
                seen += 1;
                let value: String = text[at + homedir.len()..].chars().take(120).collect();
                if !SPELLED.iter().any(|helper| value.contains(helper)) {
                    found.push(format!("{name}: --homedir {}", value.trim()));
                }
            }
            for (at, _) in text.match_indices(gnupghome) {
                seen += 1;
                let value = text[at + gnupghome.len()..].lines().next().unwrap_or("");
                let raw_path = [".path()", ".join(", "home()"]
                    .iter()
                    .any(|path| value.contains(path));
                if raw_path && !SPELLED.iter().any(|helper| value.contains(helper)) {
                    found.push(format!("{name}: GNUPGHOME {}", value.trim()));
                }
            }
        }
        assert!(seen >= 20, "the scan read {seen} gpg homes");
        assert!(
            found.is_empty(),
            "hand gpg its home through path_for_subprocess_env (tests: \
             test_helpers::package_signing::gpg_in_home, gpg_path):\n{}",
            found.join("\n")
        );
    }

    /// The gpg-only spelling reaches no tool that reads Windows paths: the
    /// package-sign stage's openssl runs and the apk key variable the
    /// determinism build hands nfpm and openssl.
    #[test]
    fn a_path_for_openssl_or_nfpm_is_never_spelled_for_gpg() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let gpg_form = concat!("path_for_subprocess", "_env(");
        let openssl =
            std::fs::read_to_string(root.join("crates/stage-nfpm/src/resign/openssl.rs")).unwrap();
        assert!(!openssl.contains(gpg_form), "resign/openssl.rs");
        assert!(
            openssl.contains("path_for_native_tool("),
            "resign/openssl.rs"
        );
        let env = std::fs::read_to_string(root.join("crates/cli/src/determinism_harness/env.rs"))
            .unwrap();
        let apk = env
            .split("\"APK_PRIVATE_KEY_PATH\"")
            .nth(1)
            .expect("env.rs sets APK_PRIVATE_KEY_PATH");
        let value: String = apk.chars().take(160).collect();
        assert!(value.contains("path_for_native_tool("), "{value}");
    }

    #[test]
    fn msys_drive_form_passes_through_posix() {
        // No `<drive>:/` prefix => returned unchanged (native gpg + cosign
        // consume this drive-letter/POSIX form directly).
        assert_eq!(
            to_msys_drive_form("/already/posix/path"),
            "/already/posix/path"
        );
    }
}
