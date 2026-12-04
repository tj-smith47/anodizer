//! What a test of package signing needs: whether the signers run on this
//! host, and the package fixtures under
//! `crates/core/src/package_signature/fixtures/`.

use std::path::Path;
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
