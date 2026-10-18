//! A top-level or repository-level entry's `skip:` and `if:` gates read the
//! version of the crate it publishes for, in every config mode, and a crate
//! with no release tag reads its gates as active with one warning naming it.

use anodizer_core::Publisher;
use anodizer_core::config::SchemaEntry;
use anodizer_core::config::{
    ArtifactoryConfig, AurSourceConfig, CloudSmithConfig, Config, DockerHubConfig, GemFuryConfig,
    HomebrewCaskConfig, HomebrewCoreConfig, NpmConfig, PypiConfig, ReleaseConfig, UploadConfig,
};
use anodizer_core::context::{Context, ContextOptions};
use anodizer_core::test_helpers::tag_families::{
    SCOPE_MODES, scope_mode_config, scope_mode_ctx, scope_mode_version, two_family_repo,
};

/// A publisher beside a function that gives it one gated entry for a crate.
type Member = (Box<dyn Publisher>, fn(&mut Config, &str));

/// Every publisher whose entries are top-level or repository-level, beside a
/// function that gives it one entry for crate `app` gated on `gate`.
fn population() -> Vec<Member> {
    vec![
        (
            Box::new(crate::artifactory::ArtifactoryPublisher::new()),
            |c, gate| {
                c.artifactories = Some(vec![ArtifactoryConfig {
                    ids: Some(vec!["app".to_string()]),
                    if_condition: Some(gate.to_string()),
                    ..Default::default()
                }]);
            },
        ),
        (
            Box::new(crate::uploads::UploadsPublisher::new()),
            |c, gate| {
                c.uploads = Some(vec![UploadConfig {
                    ids: Some(vec!["app".to_string()]),
                    if_condition: Some(gate.to_string()),
                    ..Default::default()
                }]);
            },
        ),
        (
            Box::new(crate::cloudsmith::CloudsmithPublisher::new()),
            |c, gate| {
                c.cloudsmiths = Some(vec![CloudSmithConfig {
                    ids: Some(vec!["app".to_string()]),
                    if_condition: Some(gate.to_string()),
                    ..Default::default()
                }]);
            },
        ),
        (
            Box::new(crate::gemfury::GemFuryPublisher::new()),
            |c, gate| {
                c.gemfury = Some(vec![GemFuryConfig {
                    ids: Some(vec!["app".to_string()]),
                    if_condition: Some(gate.to_string()),
                    ..Default::default()
                }]);
            },
        ),
        (Box::new(crate::iru::IruPublisher::new()), |c, gate| {
            c.iru.url = Some("https://iru.example.com".to_string());
            c.iru.ids = Some(vec!["app".to_string()]);
            c.iru.if_condition = Some(gate.to_string());
        }),
        (
            Box::new(crate::homebrew::publisher::HomebrewPublisher::new()),
            |c, gate| {
                c.homebrew_casks = Some(vec![HomebrewCaskConfig {
                    ids: Some(vec!["app".to_string()]),
                    if_condition: Some(gate.to_string()),
                    ..Default::default()
                }]);
            },
        ),
        (Box::new(crate::npm::NpmPublisher::new()), |c, gate| {
            c.npms = Some(vec![NpmConfig {
                ids: Some(vec!["app".to_string()]),
                if_condition: Some(gate.to_string()),
                ..Default::default()
            }]);
        }),
        (
            Box::new(crate::pypi::publisher::PypiPublisher::new()),
            |c, gate| {
                c.pypis = Some(vec![PypiConfig {
                    ids: Some(vec!["app".to_string()]),
                    if_condition: Some(gate.to_string()),
                    ..Default::default()
                }]);
            },
        ),
        (
            Box::new(crate::homebrew_core::publisher::HomebrewCorePublisher::new()),
            |c, gate| {
                c.homebrew_cores = Some(vec![HomebrewCoreConfig {
                    ids: Some(vec!["app".to_string()]),
                    if_condition: Some(gate.to_string()),
                    ..Default::default()
                }]);
            },
        ),
        (
            Box::new(crate::dockerhub::DockerhubPublisher::new()),
            |c, gate| {
                c.dockerhub = Some(vec![DockerHubConfig {
                    if_condition: Some(gate.to_string()),
                    ..Default::default()
                }]);
            },
        ),
        (
            Box::new(crate::mcp::publisher::McpPublisher::new()),
            |c, gate| {
                c.mcp.name = Some("io.github.demo/app".to_string());
                c.mcp.if_condition = Some(gate.to_string());
            },
        ),
        (
            Box::new(crate::schemastore::SchemastorePublisher::new()),
            |c, gate| {
                c.schemastore.if_condition = Some(gate.to_string());
                c.schemastore.schemas = vec![SchemaEntry {
                    name: "demo".to_string(),
                    ..Default::default()
                }];
            },
        ),
        (
            Box::new(crate::aur_source::AurSourcePublisher::new()),
            |c, gate| {
                c.aur_sources = Some(vec![AurSourceConfig {
                    if_condition: Some(gate.to_string()),
                    ..Default::default()
                }]);
            },
        ),
    ]
}

/// `mode`'s config with `app` as the release owner, so an entry owned by
/// the release owner publishes for `app`.
fn owner_app_config(mode: &str) -> Config {
    scope_mode_config(mode, |c| {
        if c.name == "app" {
            c.release = Some(ReleaseConfig::default());
        }
    })
}

#[test]
fn a_top_level_entry_gate_reads_the_version_of_its_crate_in_every_config_mode() {
    let repo = two_family_repo();
    let mut failures = Vec::new();
    for mode in SCOPE_MODES {
        let app_version = scope_mode_version(mode, "app");
        for (publisher, configure) in population() {
            for gate_version in ["1.0.0", "2.0.0"] {
                let mut config = owner_app_config(mode);
                configure(
                    &mut config,
                    &format!("{{{{ eq .Version \"{gate_version}\" }}}}"),
                );
                let ctx: Context = scope_mode_ctx(repo.path(), config, ContextOptions::default());
                let inactive = publisher.config_fully_inactive(&ctx);
                let expected = gate_version != app_version;
                if inactive != expected {
                    failures.push(format!(
                        "{mode}: {} with if: eq .Version \"{gate_version}\" read as {} (app is {app_version})",
                        publisher.name(),
                        if inactive { "inactive" } else { "active" }
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn a_crate_with_no_release_tag_reads_its_gates_as_active_with_one_warning_in_every_config_mode() {
    let repo = two_family_repo();
    for mode in SCOPE_MODES {
        for (publisher, configure) in population() {
            let mut config = scope_mode_config(mode, |c| {
                if c.name == "app" {
                    c.release = Some(ReleaseConfig::default());
                    if mode == "per-crate" {
                        c.tag_template = Some("never-v{{ .Version }}".to_string());
                    }
                }
            });
            // Off under the run's version (core's 1.0.0) and under app's
            // 2.0.0 alike, so only reading the gate as active passes.
            configure(&mut config, "{{ eq .Version \"9.9.9\" }}");
            let capture = anodizer_core::log::LogCapture::new();
            let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
            ctx.with_log_capture(capture.clone());
            let first = publisher.config_fully_inactive(&ctx);
            let second = publisher.config_fully_inactive(&ctx);
            let warning = anodizer_core::env_preflight::untagged_gate_warning("app");
            let warnings: Vec<String> = capture
                .warn_messages()
                .into_iter()
                .filter(|m| m.contains("no release tag"))
                .collect();
            if mode == "per-crate" {
                assert!(
                    !first && !second,
                    "{mode}: {} read app's gate under another crate's version",
                    publisher.name()
                );
                assert_eq!(warnings, vec![warning], "{mode}: {}", publisher.name());
            } else {
                assert!(
                    first && second,
                    "{mode}: {} must read the shared version 1.0.0",
                    publisher.name()
                );
                assert!(
                    warnings.is_empty(),
                    "{mode}: {}: {warnings:?}",
                    publisher.name()
                );
            }
        }
    }
}

/// A top-level entry gated on `.CrateName` outside a per-crate config is
/// read in the run's scope, where `CrateName` is empty, by the publishers
/// under `RUN_SCOPE_ENTRY_KEYS`: each reads it as inactive and `check
/// config` names the gate. The publishers under `OWNER_SCOPE_ENTRY_KEYS`
/// read it in the release owner's scope, where it matches, and are not
/// named. A per-crate config reads it in app's pass and gets no warning.
/// Each member's config key is in exactly one list, so a new top-level
/// publisher key fails here until it is placed.
#[test]
fn a_crate_name_gate_on_a_top_level_entry_is_named_by_check_config_outside_a_per_crate_config() {
    use crate::crate_name_gates::{
        OWNER_SCOPE_ENTRY_KEYS, RUN_SCOPE_ENTRY_KEYS, crate_name_gate_warnings,
    };
    let repo = two_family_repo();
    let gate = r#"{{ eq .CrateName "app" }}"#;
    let default_keys = serde_json::to_value(owner_app_config("single")).unwrap();
    for mode in SCOPE_MODES {
        for (publisher, configure) in population() {
            let mut config = owner_app_config(mode);
            configure(&mut config, gate);
            let warnings = crate_name_gate_warnings(&config);
            let json = serde_json::to_value(&config).unwrap();
            let changed: Vec<&String> = json
                .as_object()
                .unwrap()
                .iter()
                .filter(|(k, v)| *k != "crates" && default_keys.get(k.as_str()) != Some(*v))
                .map(|(k, _)| k)
                .collect();
            let [key] = changed[..] else {
                panic!("{}: one key changes, not {changed:?}", publisher.name());
            };
            let run_scope = RUN_SCOPE_ENTRY_KEYS.contains(&key.as_str());
            assert!(
                run_scope != OWNER_SCOPE_ENTRY_KEYS.contains(&key.as_str()),
                "{}: '{key}' must be in exactly one of RUN_SCOPE_ENTRY_KEYS and \
                 OWNER_SCOPE_ENTRY_KEYS",
                publisher.name()
            );
            let ctx: Context = scope_mode_ctx(repo.path(), config, ContextOptions::default());
            let inactive = publisher.config_fully_inactive(&ctx);
            if mode == "per-crate" || !run_scope {
                assert!(!inactive, "{mode}: {} '{key}'", publisher.name());
                assert!(warnings.is_empty(), "{mode}: {warnings:?}");
                continue;
            }
            assert!(
                inactive,
                "{mode}: {} matched an empty CrateName",
                publisher.name()
            );
            let path = if json[key.as_str()].is_array() {
                format!("{key}[0]")
            } else {
                key.to_string()
            };
            assert_eq!(
                warnings,
                vec![format!(
                    "top-level {path}: its if gate reads .CrateName, which is empty outside a \
                     per-crate config, so the gate never matches"
                )],
                "{mode}: {}",
                publisher.name()
            );
        }
    }
}

/// Every publisher whose top-level entry can select several crates, beside a
/// function that gives it one entry with no `ids:` gated on `gate`.
fn several_crate_population() -> Vec<Member> {
    vec![
        (
            Box::new(crate::artifactory::ArtifactoryPublisher::new()),
            |c, gate| {
                c.artifactories = Some(vec![ArtifactoryConfig {
                    if_condition: Some(gate.to_string()),
                    ..Default::default()
                }]);
            },
        ),
        (
            Box::new(crate::uploads::UploadsPublisher::new()),
            |c, gate| {
                c.uploads = Some(vec![UploadConfig {
                    if_condition: Some(gate.to_string()),
                    ..Default::default()
                }]);
            },
        ),
        (
            Box::new(crate::cloudsmith::CloudsmithPublisher::new()),
            |c, gate| {
                c.cloudsmiths = Some(vec![CloudSmithConfig {
                    if_condition: Some(gate.to_string()),
                    ..Default::default()
                }]);
            },
        ),
        (
            Box::new(crate::gemfury::GemFuryPublisher::new()),
            |c, gate| {
                c.gemfury = Some(vec![GemFuryConfig {
                    if_condition: Some(gate.to_string()),
                    ..Default::default()
                }]);
            },
        ),
        (Box::new(crate::iru::IruPublisher::new()), |c, gate| {
            c.iru.url = Some("https://iru.example.com".to_string());
            c.iru.if_condition = Some(gate.to_string());
        }),
        (
            Box::new(crate::homebrew::publisher::HomebrewPublisher::new()),
            |c, gate| {
                c.homebrew_casks = Some(vec![HomebrewCaskConfig {
                    if_condition: Some(gate.to_string()),
                    ..Default::default()
                }]);
            },
        ),
    ]
}

/// A top-level entry with no `ids:` selects every crate, so it is active
/// when any crate's version lets it through and inactive only when none
/// does, in every config mode.
#[test]
fn a_top_level_entry_over_several_crates_is_active_when_any_crate_passes_its_gate_in_every_config_mode()
 {
    let repo = two_family_repo();
    let mut failures = Vec::new();
    for mode in SCOPE_MODES {
        for (publisher, configure) in several_crate_population() {
            for gate_version in ["1.0.0", "2.0.0", "9.9.9"] {
                let mut config = owner_app_config(mode);
                configure(
                    &mut config,
                    &format!("{{{{ eq .Version \"{gate_version}\" }}}}"),
                );
                let ctx: Context = scope_mode_ctx(repo.path(), config, ContextOptions::default());
                let inactive = publisher.config_fully_inactive(&ctx);
                let expected = !["core", "app"]
                    .iter()
                    .any(|c| scope_mode_version(mode, c) == gate_version);
                if inactive != expected {
                    failures.push(format!(
                        "{mode}: {} with if: eq .Version \"{gate_version}\" read as {}",
                        publisher.name(),
                        if inactive { "inactive" } else { "active" }
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The warning `advanced/monorepo.md` quotes for a crate with no release tag
/// is the one the gate prints, and it is the page's only `Warning ` line.
#[test]
fn the_untagged_crate_warning_quoted_in_the_monorepo_docs_is_what_the_gate_prints() {
    let repo = two_family_repo();
    let (publisher, configure) = population()
        .into_iter()
        .next()
        .expect("a publisher in the population");
    let mut config = scope_mode_config("per-crate", |c| {
        if c.name == "app" {
            c.release = Some(ReleaseConfig::default());
            c.tag_template = Some("never-v{{ .Version }}".to_string());
        }
    });
    configure(&mut config, "{{ eq .Version \"9.9.9\" }}");
    let capture = anodizer_core::log::LogCapture::new();
    let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
    ctx.with_log_capture(capture.clone());
    publisher.config_fully_inactive(&ctx);
    let produced: Vec<String> = capture
        .warn_messages()
        .into_iter()
        .filter(|m| m.contains("no release tag"))
        .collect();
    let quoted: Vec<String> =
        anodizer_core::test_helpers::docs_pages::read_docs_page("advanced/monorepo.md")
            .lines()
            .filter_map(|line| line.trim_start().strip_prefix("Warning "))
            .map(str::to_string)
            .collect();
    assert_eq!(quoted.len(), 1, "advanced/monorepo.md quotes {quoted:?}");
    assert_eq!(produced, quoted);
}
