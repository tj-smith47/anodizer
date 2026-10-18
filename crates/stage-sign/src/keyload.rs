//! Offline cosign signing-key load verification for the preflight gate.
//!
//! `cosign public-key --key <ref>` reads the private key referenced by
//! `<ref>`, decrypts it (consulting `COSIGN_PASSWORD` for an encrypted key),
//! and prints the derived public key. It performs no transparency-log upload
//! and contacts no network — it is a purely local key-load round-trip. The
//! preflight gate runs it before a tag is cut so a key whose password is wrong
//! or missing fails the gate up front instead of wasting an entire
//! build + determinism run that would only fail later in the sign stage.
//!
//! The check is adaptive across key encryption: an UNENCRYPTED key loads with
//! an empty `COSIGN_PASSWORD`; an ENCRYPTED key requires the correct password.
//! Both are validated by the same load — no static "password must be non-empty"
//! rule (which would false-fail an unencrypted production key).

use anodizer_core::log::StageLogger;
use anodizer_core::{EnvSource, ProcessEnvSource};
use std::process::Command;

/// Cosign's own env var for an encrypted private key's password.
const COSIGN_PASSWORD_ENV: &str = "COSIGN_PASSWORD";

/// Outcome of an offline cosign key-load verification.
#[derive(Debug)]
pub enum CosignKeyLoad {
    /// The key reference loaded successfully (the password decrypted it, or it
    /// was unencrypted and loaded with an empty password).
    Loaded,
    /// `cosign` is not installed on this runner, so the load could not be
    /// attempted. The caller should WARN (not fail): the key/password combo is
    /// validated at sign time on a runner that does carry cosign.
    CosignUnavailable,
    /// The probe for `cosign` itself errored with a non-`NotFound` I/O failure
    /// (e.g. permission denied spawning the version check), so its presence
    /// could NOT be determined — distinct from a definitive "absent" (a
    /// not-on-PATH `NotFound` folds into [`CosignKeyLoad::CosignUnavailable`]).
    /// Carries the probe error so the caller can name it
    /// instead of masquerading the failure as a clean absence. Like
    /// [`CosignKeyLoad::CosignUnavailable`] the caller WARNs (sign time
    /// re-validates), but the reported reason tells the operator the precheck
    /// was skipped because the probe broke, not because cosign is missing.
    CosignProbeFailed(String),
    /// `cosign` is installed but the key failed to load — a genuinely bad
    /// secret (wrong or missing password for an encrypted key, malformed key
    /// material). Carries cosign's diagnostic for the operator. The caller
    /// must treat this as a hard preflight failure.
    Failed(String),
}

/// Offline-verify that the cosign private key referenced by `key_ref` (e.g.
/// `env://COSIGN_KEY`) loads with the resolved `COSIGN_PASSWORD`.
///
/// Delegates to `verify_cosign_key_loads_with_env` with a
/// [`ProcessEnvSource`], so the relevant secrets are resolved from the real
/// process environment (the same secrets the preflight job already injects)
/// and forwarded explicitly onto the spawned `cosign` command.
pub fn verify_cosign_key_loads(key_ref: &str, log: &StageLogger) -> CosignKeyLoad {
    verify_cosign_key_loads_with_env(key_ref, &ProcessEnvSource, log)
}

/// The time limit on `cosign public-key`. A `kms://`, `hashivault://`,
/// `awskms://`, `gcpkms://` or `azurekms://` key is read from its service over
/// the network, and the preflight that runs this takes no `--timeout`, so five
/// minutes ends a read no key service takes that long to answer.
pub const COSIGN_PUBLIC_KEY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// [`EnvSource`]-injecting form of [`verify_cosign_key_loads`].
///
/// Spawns `cosign public-key --key <key_ref>`, which reads and decrypts the
/// private key locally and prints its public half. The secrets cosign needs
/// are resolved from `env` and forwarded **explicitly** onto the child
/// command (never relied on as ambient inheritance, so the path is testable
/// without mutating the process env):
///
/// - If `key_ref` is an `env://VAR` reference and `VAR` is present in `env`,
///   that `VAR=<value>` is set on the command so cosign can resolve the key.
/// - If `COSIGN_PASSWORD` is present in `env`, it is set on the command so an
///   encrypted key decrypts.
///
/// A secret absent from `env` is left unset on the command, so the child's
/// default ambient inheritance still applies (production behavior is
/// byte-identical to consulting the inherited environment). `COSIGN_YES` is
/// exported so the run is non-interactive. No tlog, no network, no publish.
///
/// Returns [`CosignKeyLoad::CosignUnavailable`] when cosign is absent (caller
/// WARNs), [`CosignKeyLoad::CosignProbeFailed`] when the availability probe
/// itself errored (caller WARNs, naming the probe error), [`CosignKeyLoad::Loaded`]
/// on a successful load, and [`CosignKeyLoad::Failed`] with cosign's stderr when
/// the key fails to load. That stderr is redacted against `log`'s table plus
/// the env the child was given, so a key or password resolved from `env`
/// rather than the process environment is masked too.
pub fn verify_cosign_key_loads_with_env(
    key_ref: &str,
    env: &dyn EnvSource,
    log: &StageLogger,
) -> CosignKeyLoad {
    match anodizer_core::tool_detect::runs("cosign") {
        anodizer_core::tool_detect::ToolProbe::Available => {}
        // Definitively absent: the load can't be attempted; sign time
        // re-validates on a runner that carries cosign.
        anodizer_core::tool_detect::ToolProbe::Unavailable => {
            return CosignKeyLoad::CosignUnavailable;
        }
        // Probe failure (e.g. permission denied) means presence is UNKNOWN,
        // not "absent": return the I/O error so the caller's WARN names it
        // rather than masquerading a broken probe as a clean skip of this
        // security-relevant precheck.
        anodizer_core::tool_detect::ToolProbe::ProbeFailed(e) => {
            return CosignKeyLoad::CosignProbeFailed(format!(
                "could not probe cosign availability: {e}"
            ));
        }
    }

    // `--key=<ref>` (single-token form) so a `key_ref` that itself contains a
    // shell-significant char cannot be misparsed as a separate positional.
    let mut command = Command::new("cosign");
    command
        .arg("public-key")
        .arg(format!("--key={key_ref}"))
        .current_dir(anodizer_core::path_util::probe_dir())
        .env(crate::process::COSIGN_CONSENT_ENV, "true");

    // Forward the key var explicitly when `key_ref` is `env://VAR`: cosign
    // resolves the ref by reading `VAR` from its OWN child environment, so the
    // value must be planted on the command rather than left to ambient inherit.
    if let Some(var) = key_ref.strip_prefix("env://")
        && let Some(value) = env.var(var)
    {
        command.env(var, value);
    }
    // Forward COSIGN_PASSWORD explicitly so an encrypted key can decrypt.
    if let Some(password) = env.var(COSIGN_PASSWORD_ENV) {
        command.env(COSIGN_PASSWORD_ENV, password);
    }

    let child_log = log.with_child_env(&command);
    let output = match anodizer_core::run::run_capture_timeout(
        &mut command,
        &child_log,
        "cosign public-key",
        anodizer_core::run::fixed_limit(COSIGN_PUBLIC_KEY_TIMEOUT),
    ) {
        Ok(o) => o,
        Err(e) => {
            return CosignKeyLoad::Failed(child_log.redact(&format!(
                "running `cosign public-key --key={key_ref}` failed: {e:#}"
            )));
        }
    };
    if output.status.success() {
        return CosignKeyLoad::Loaded;
    }
    let stderr = child_log.redact(&String::from_utf8_lossy(&output.stderr));
    let detail = stderr.trim();
    let detail = if detail.is_empty() {
        format!(
            "cosign failed ({})",
            anodizer_core::text::exit_text(output.status.code())
        )
    } else {
        detail.to_string()
    };
    CosignKeyLoad::Failed(detail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anodizer_core::log::Verbosity;
    use anodizer_core::{MapEnvSource, harness_signing};

    /// A password and a key resolved from the injected env — never the
    /// process env the logger's own table is built from — are masked in the
    /// failure detail, because the detail is redacted against the env the
    /// child was given.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial(path_env)]
    fn a_failed_load_redacts_the_password_and_key_the_child_was_given() {
        let tools = anodizer_core::test_helpers::fake_tool::FakeToolDir::new();
        tools
            .tool("cosign")
            .script(
                "if [ \"$1\" = public-key ]; then\n\
                 echo \"error: decrypt with $COSIGN_PASSWORD failed for $COSIGN_KEY\" >&2\n\
                 exit 1\nfi\nexit 0\n",
            )
            .install();
        let _path = tools.activate();
        let env = MapEnvSource::new()
            .with("COSIGN_KEY", "hunter2-key-material")
            .with("COSIGN_PASSWORD", "hunter2-key-password");
        let log = StageLogger::new("preflight", Verbosity::Quiet);
        let CosignKeyLoad::Failed(detail) =
            verify_cosign_key_loads_with_env("env://COSIGN_KEY", &env, &log)
        else {
            panic!("the stub fails the load");
        };
        assert!(
            detail.contains("decrypt with") && detail.contains("failed for"),
            "cosign's diagnostic must still be carried: {detail}"
        );
        assert!(
            !detail.contains("hunter2-key-password") && !detail.contains("hunter2-key-material"),
            "the child's secrets leaked into the detail: {detail}"
        );
    }

    /// Probe cosign for a gated test: `true` when present. A probe ERROR is
    /// reported through `reason` (never silently collapsed into a bare
    /// "absent"), so a skipped test records why cosign was unusable.
    fn cosign_present() -> (bool, String) {
        use anodizer_core::tool_detect::ToolProbe;
        match anodizer_core::tool_detect::runs("cosign") {
            ToolProbe::Available => (true, "cosign=present".to_string()),
            ToolProbe::Unavailable => (false, "cosign=absent".to_string()),
            ToolProbe::ProbeFailed(e) => (false, format!("cosign=probe-error({e})")),
        }
    }

    /// Generates an ephemeral ENCRYPTED cosign keypair (the harness uses a
    /// non-empty password), then asserts the load is adaptive on the password:
    /// the correct password LOADS the key (`Loaded`); a wrong password FAILS
    /// (`Failed`). Skips cleanly when cosign is absent so CI without cosign
    /// keeps passing.
    #[test]
    #[serial_test::serial(path_env)]
    fn correct_password_loads_wrong_password_fails() {
        let (present, reason) = cosign_present();
        if !present {
            eprintln!("skipping correct_password_loads_wrong_password_fails: {reason}");
            return;
        }
        // Provisioning writes the ephemeral cosign.key into a tempdir and
        // returns its PEM contents + the password that encrypts it.
        let keys = harness_signing::provision_ephemeral_keys(1_715_000_000)
            .expect("provision ephemeral cosign keypair");

        // env://COSIGN_KEY load with the CORRECT password must succeed. Secrets
        // are injected through the EnvSource injection point, not the process env, so the
        // test never races a parallel test over the global env.
        let log = StageLogger::new("preflight", Verbosity::Quiet);
        let good_env = MapEnvSource::new()
            .with("COSIGN_KEY", &keys.cosign_key_contents)
            .with("COSIGN_PASSWORD", &keys.cosign_password);
        let ok = verify_cosign_key_loads_with_env("env://COSIGN_KEY", &good_env, &log);
        assert!(
            matches!(ok, CosignKeyLoad::Loaded),
            "correct password must load the key, got {ok:?}"
        );

        // A WRONG password must fail the load (the harness key is encrypted).
        let bad_env = MapEnvSource::new()
            .with("COSIGN_KEY", &keys.cosign_key_contents)
            .with("COSIGN_PASSWORD", "definitely-not-the-password");
        let bad = verify_cosign_key_loads_with_env("env://COSIGN_KEY", &bad_env, &log);
        assert!(
            matches!(bad, CosignKeyLoad::Failed(_)),
            "wrong password must fail to load the encrypted key, got {bad:?}"
        );
    }

    /// False-positive guard: an UNENCRYPTED cosign key (generated with an empty
    /// `COSIGN_PASSWORD`) must LOAD with an empty password. This proves the
    /// adaptive load imposes no "password must be non-empty" rule — such a rule
    /// would false-fail an unencrypted production key at preflight. Generates
    /// the key in a tempdir (cosign's default `cosign.key`/`cosign.pub` names,
    /// no `--output-key-prefix` for older-cosign compatibility) and points
    /// `env://COSIGN_KEY` at its PEM. Skips cleanly when cosign is absent.
    #[test]
    #[serial_test::serial(path_env)]
    fn unencrypted_key_loads_with_empty_password() {
        use std::process::Command;
        let (present, reason) = cosign_present();
        if !present {
            eprintln!("skipping unencrypted_key_loads_with_empty_password: {reason}");
            return;
        }
        let tmp = tempfile::tempdir().expect("tempdir for unencrypted keygen");
        // Empty COSIGN_PASSWORD ⇒ cosign writes an UNENCRYPTED private key.
        let out = Command::new("cosign")
            .args(["generate-key-pair"])
            .current_dir(tmp.path())
            .env("COSIGN_PASSWORD", "")
            .output()
            .expect("spawn cosign generate-key-pair");
        assert!(
            out.status.success(),
            "cosign generate-key-pair (unencrypted) must succeed: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let pem = std::fs::read_to_string(tmp.path().join("cosign.key"))
            .expect("read generated unencrypted cosign.key");

        // Secrets injected through the EnvSource injection point (not the process env): an
        // empty COSIGN_PASSWORD is forwarded explicitly so cosign loads the
        // unencrypted key without an interactive prompt.
        let env = MapEnvSource::new()
            .with("COSIGN_KEY", &pem)
            .with("COSIGN_PASSWORD", "");
        let log = StageLogger::new("preflight", Verbosity::Quiet);
        let loaded = verify_cosign_key_loads_with_env("env://COSIGN_KEY", &env, &log);
        assert!(
            matches!(loaded, CosignKeyLoad::Loaded),
            "an unencrypted key must load with an empty password (no non-empty-password rule), got {loaded:?}"
        );
    }

    /// A `cosign public-key` that never answers (a `kms://` key whose
    /// service does not reply) is ended at its fixed limit, which the test
    /// shortens to half a second, and the load fails naming the command.
    /// The stub answers the availability probe and waits only on
    /// `public-key`.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial(path_env)]
    fn a_cosign_public_key_past_its_limit_is_ended_and_named() {
        let tools = anodizer_core::test_helpers::fake_tool::FakeToolDir::new();
        tools
            .tool("cosign")
            .script("if [ \"$1\" = public-key ]; then sleep 30; fi\nexit 0\n")
            .install();
        let _path = tools.activate();
        let _short =
            anodizer_core::run::shorten_fixed_limits(std::time::Duration::from_millis(500));
        let log = StageLogger::new("preflight", Verbosity::Quiet);
        let started = std::time::Instant::now();
        let CosignKeyLoad::Failed(detail) =
            verify_cosign_key_loads_with_env("kms://never-answers", &MapEnvSource::new(), &log)
        else {
            panic!("a load that never answers fails");
        };
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "the load was not ended at its limit: {:?}",
            started.elapsed()
        );
        assert!(
            detail.starts_with("running `cosign public-key --key=kms://never-answers` failed: "),
            "{detail}"
        );
        assert!(
            detail.ends_with("cosign public-key: child did not exit within 500ms; killed"),
            "{detail}"
        );
    }
}
