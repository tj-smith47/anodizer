//! The line the hooks page quotes for a hook killed at its time limit is
//! what the binary prints for that run.
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

mod common;

/// The page's run is a `before` hook `./scripts/stage.sh` under the default
/// 30-minute limit. The test runs the same hook under `timeout: 1s` and
/// reads the limit in its output as the default the page names. The hook's
/// shell is `sh -c`, so the test runs on Unix hosts.
#[cfg(unix)]
#[test]
fn the_kill_line_quoted_in_the_hooks_docs_is_what_a_release_prints() {
    use std::os::unix::process::CommandExt as _;

    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path();
    common::bootstrap_minimal_cargo_repo(dir, "hookdocs");
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    let script = dir.join("scripts/stage.sh");
    anodizer_core::test_helpers::fake_tool::write_executable_script(&script, "exec sleep 30\n");
    let config = std::fs::read_to_string(dir.join(".anodizer.yaml")).unwrap();
    std::fs::write(
        dir.join(".anodizer.yaml"),
        format!("before:\n  hooks:\n    - cmd: ./scripts/stage.sh\n      timeout: 1s\n{config}"),
    )
    .unwrap();

    // A group of its own keeps anodizer off the terminal's foreground, where
    // a hook would run without its limit.
    let out = anodizer_core::test_helpers::network_guard::offline(env!("CARGO_BIN_EXE_anodizer"))
        .args(["release", "--snapshot", "--clean"])
        .current_dir(dir)
        .env("NO_COLOR", "1")
        .stdin(std::process::Stdio::null())
        .process_group(0)
        .output()
        .unwrap();
    assert!(!out.status.success(), "the hook outlives its limit");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let printed: Vec<String> = stderr
        .lines()
        .filter_map(|l| l.trim_start().strip_prefix("Error "))
        .map(|l| l.replace("within 1s and", "within 30m and"))
        .collect();

    let page = anodizer_core::test_helpers::docs_pages::read_docs_page("general/hooks.md");
    let all: Vec<&str> = page
        .lines()
        .filter_map(|l| l.trim_start().strip_prefix("Error "))
        .collect();
    // The page's other Error line, the `--skip` refusal, is held by
    // `the_skip_error_quoted_in_the_hooks_docs_is_what_the_validator_produces`
    // (`crates/core/src/context/tests.rs`).
    assert_eq!(all.len(), 2, "the errors the page quotes");
    let quoted: Vec<String> = all
        .into_iter()
        .filter(|l| l.contains("did not finish within"))
        .map(String::from)
        .collect();
    assert_eq!(printed, quoted, "stderr:\n{stderr}");
}
