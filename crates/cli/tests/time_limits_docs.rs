//! The fixed time limits the release-resilience page lists are the limits
//! the code runs under.
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

use anodizer_core::test_helpers::docs_pages::read_docs_page;
use anodizer_core::text::duration_text;
use std::collections::BTreeMap;
use std::time::Duration;

/// Every named limit with no config key, by the name the page gives it.
fn limits() -> BTreeMap<&'static str, Duration> {
    BTreeMap::from([
        ("GH_API_TIMEOUT", anodizer_core::git::GH_API_TIMEOUT),
        ("GIT_PUSH_TIMEOUT", anodizer_core::git::GIT_PUSH_TIMEOUT),
        (
            "GIT_REMOTE_READ_TIMEOUT",
            anodizer_core::git::GIT_REMOTE_READ_TIMEOUT,
        ),
        (
            "CARGO_UPDATE_TIMEOUT",
            anodizer_core::cargo_lock::CARGO_UPDATE_TIMEOUT,
        ),
        (
            "CARGO_PACKAGE_TIMEOUT",
            anodizer_core::cargo_package::CARGO_PACKAGE_TIMEOUT,
        ),
        (
            "CARGO_YANK_TIMEOUT",
            anodizer_stage_publish::cargo::CARGO_YANK_TIMEOUT,
        ),
        (
            "NPM_REGISTRY_TIMEOUT",
            anodizer_stage_publish::npm::publish::NPM_REGISTRY_TIMEOUT,
        ),
        (
            "COSIGN_PUBLIC_KEY_TIMEOUT",
            anodizer_stage_sign::COSIGN_PUBLIC_KEY_TIMEOUT,
        ),
    ])
}

#[test]
fn the_fixed_time_limits_on_the_resilience_page_are_the_limits_the_code_runs_under() {
    let page = read_docs_page("advanced/release-resilience.md");
    let section = page
        .split("\n## Fixed time limits\n")
        .nth(1)
        .and_then(|rest| rest.split("\n## ").next())
        .expect("release-resilience.md has a `## Fixed time limits` section");
    let listed: BTreeMap<String, String> = section
        .lines()
        .filter_map(|line| {
            let cells: Vec<&str> = line.split('|').map(str::trim).collect();
            let name = cells.get(1)?.strip_prefix('`')?.strip_suffix('`')?;
            Some((name.to_string(), cells.get(2)?.to_string()))
        })
        .collect();
    let expected: BTreeMap<String, String> = limits()
        .into_iter()
        .map(|(name, limit)| (name.to_string(), duration_text(limit)))
        .collect();
    assert_eq!(
        listed, expected,
        "the page's table and the code's limits differ"
    );

    let key_default =
        duration_text(anodizer_core::config::PreflightConfig::DEFAULT_CARGO_DRY_RUN_TIMEOUT);
    assert!(
        section.contains(&format!(
            "`preflight.cargo_dry_run_timeout` (default {key_default})"
        )),
        "the section names the dry-run key with its default {key_default}"
    );
}
