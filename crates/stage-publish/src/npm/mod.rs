//! NPM registry publisher.
//!
//! Two distribution modes (see [`anodizer_core::config::NpmMode`]):
//! * `optional-deps` (default for a Rust release): emits npm's native
//!   per-platform packages + a metapackage whose `optionalDependencies` list
//!   them; npm's `os`/`cpu`/`libc` resolution installs only the matching
//!   prebuilt — no download, no postinstall. The pattern leading Rust CLIs
//!   ship binaries through npm with (biome, git-cliff).
//! * `postinstall`: emits a single `package.json` + `postinstall.js` shim that
//!   downloads + sha256-verifies the OS/arch-matching archive at install time.
//!
//! The artifacts already exist (release archives + per-target binaries from
//! the build/archive stages); this publisher wraps them in `npm i`-installable
//! packages and pushes to the configured registry (default
//! `https://registry.npmjs.org`).

mod auth;
mod manifest;
mod optional_deps;
mod platform_render;
mod promote;
pub mod publish;
pub mod publisher;
mod staging;
mod static_names;
mod stderr;
mod unpublish;

#[cfg(test)]
mod tests;

pub use manifest::PACKS;
pub use promote::{NpmPromoter, preflight as npm_promote_preflight};
pub use publish::{NpmTarget, publish_to_npm};
pub use publisher::NpmPublisher;

/// Whether `<package>@<version>` is visible on `registry` — an anonymous
/// metadata `GET <registry>/<encoded name>/<version>` answered 200.
///
/// The public counterpart of the preflight duplicate-version probe, sharing
/// its HTTP client, retry envelope, and scoped-name encoding so "visible on
/// the registry" means the same thing before and after a publish.
///
/// `Ok(true)` = a 200 (the version answers), `Ok(false)` = a definitive 404
/// (absent), `Err` = the registry could not be consulted (5xx, transport
/// failure). Landing verification must NOT treat that `Err` as "not visible":
/// an npm version is immutable once published, so folding an outage into a
/// hard finding would fail an already published, one-way-door release.
pub fn version_visible_on_registry(
    registry: &str,
    package: &str,
    version: &str,
    policy: &anodizer_core::retry::RetryPolicy,
    deadline: Option<std::time::Instant>,
    log: &anodizer_core::log::StageLogger,
) -> anyhow::Result<bool> {
    let url = format!(
        "{}/{}/{}",
        registry.trim_end_matches('/'),
        publish::encode_package_path(package),
        version,
    );
    crate::publisher_preflight::probe_version_landing(
        &url,
        "npm landing probe",
        policy,
        deadline,
        log,
    )
}

/// Every crate a release run could make the owner of one `npms:` entry,
/// read from the config alone
/// ([`anodizer_core::crate_scope::config_packing_owners`] over [`PACKS`],
/// else the release owner): the crates the publisher may name and version
/// the package after. `tag rollback`'s burn probe reads a tag no run record
/// covers through it and probes the package of every one, since the owner a
/// run chose is known only from its record.
pub fn static_entry_crate_candidates(
    config: &anodizer_core::config::Config,
    cfg: &anodizer_core::config::NpmConfig,
) -> Vec<String> {
    anodizer_core::crate_scope::config_packing_candidates(config, cfg.ids.as_deref(), &PACKS)
}

/// Every package the entry publishes for `crate_name`, read from the config
/// alone for the rollback burn probe, which asks the registry about each one:
///
/// - postinstall mode: the one package (`manifest::resolve_name`);
/// - optional-deps mode: each per-platform package of the configured targets
///   (`static_names::static_platform_names`, the publisher's own name
///   derivation), which the release publishes before the metapackage, plus
///   the metapackage unless `skip_metapackage` is literally true. A templated
///   `skip_metapackage` keeps the metapackage in the set: asking about a
///   package that was never published reads as clean.
///
/// `Err` names why a package name cannot be known outside a release run (a
/// template in a name, a `platform_name_template` that reads a variable
/// only a run provides). The
/// guard refuses then, since it cannot ask about a package it cannot name.
///
/// Public for the same reason as [`version_visible_on_registry`]: `tag
/// rollback`'s published-state guard must name the packages the publisher
/// would push.
pub fn static_published_names(
    config: &anodizer_core::config::Config,
    crate_name: &str,
    cfg: &anodizer_core::config::NpmConfig,
) -> Result<Vec<String>, String> {
    let templated = |name: &str| -> Result<String, String> {
        if name.contains("{{") {
            Err(format!(
                "its package name '{name}' is a template expression"
            ))
        } else {
            Ok(name.to_string())
        }
    };
    match cfg.mode {
        anodizer_core::config::NpmMode::Postinstall => {
            Ok(vec![templated(manifest::resolve_name(cfg, crate_name))?])
        }
        anodizer_core::config::NpmMode::OptionalDeps => {
            let mut names: Vec<String> =
                static_names::static_platform_names(config, cfg, crate_name)?
                    .into_iter()
                    .collect();
            let skipped = cfg
                .skip_metapackage
                .as_ref()
                .is_some_and(|s| !s.is_template() && s.as_bool());
            if !skipped {
                names.push(templated(optional_deps::resolve_metapackage(
                    cfg, crate_name,
                ))?);
            }
            Ok(names)
        }
    }
}

/// Static (context-free) registry endpoint for the rollback burn probe:
/// `cfg.registry` when set and not templated (trailing slash trimmed), else
/// the default npm registry. Returns `None` when `cfg.registry` is a template
/// expression — its host is unknown outside a release run, so the guard cannot
/// name where the package would be published and must fail closed.
pub fn static_registry(cfg: &anodizer_core::config::NpmConfig) -> Option<String> {
    match cfg
        .registry
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(r) if r.contains("{{") => None,
        Some(r) => Some(r.trim_end_matches('/').to_string()),
        None => Some(manifest::NPM_DEFAULT_REGISTRY.to_string()),
    }
}

#[cfg(test)]
mod version_visible_tests {
    use super::*;
    use anodizer_core::test_helpers::scripted_responder::{
        ScriptedRoute, spawn_scripted_responder,
    };

    fn policy() -> anodizer_core::retry::RetryPolicy {
        anodizer_core::retry::RetryPolicy {
            max_attempts: 1,
            base_delay: std::time::Duration::from_millis(1),
            max_delay: std::time::Duration::from_millis(2),
        }
    }

    fn logger() -> anodizer_core::log::StageLogger {
        let ctx = anodizer_core::context::Context::new(
            anodizer_core::config::Config::default(),
            anodizer_core::context::ContextOptions::default(),
        );
        ctx.logger("test")
    }

    #[test]
    fn scoped_name_probes_encoded_version_route() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        // The scoped package's `/` must reach the registry as `%2F`; a 200 on
        // exactly that route proves both the encoding and the URL shape.
        let (addr, _log) = spawn_scripted_responder(vec![ScriptedRoute {
            method: "GET",
            path_pattern: "/@scope%2Fapp/1.2.3",
            response: "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}",
            times: None,
        }]);
        assert!(
            version_visible_on_registry(
                &format!("http://{addr}/"),
                "@scope/app",
                "1.2.3",
                &policy(),
                None,
                &logger(),
            )
            .unwrap()
        );
    }

    #[test]
    fn a_postinstall_entry_publishes_one_package_and_a_templated_name_fails_closed() {
        use anodizer_core::config::{Config, NpmConfig, NpmMode};
        let config = Config::default();
        assert_eq!(
            super::static_published_names(
                &config,
                "mycrate",
                &NpmConfig {
                    mode: NpmMode::Postinstall,
                    name: Some("@scope/app".into()),
                    ..Default::default()
                }
            ),
            Ok(vec!["@scope/app".to_string()])
        );
        assert_eq!(
            super::static_published_names(
                &config,
                "mycrate",
                &NpmConfig {
                    mode: NpmMode::Postinstall,
                    ..Default::default()
                }
            ),
            Ok(vec!["mycrate".to_string()])
        );
        let err = super::static_published_names(
            &config,
            "mycrate",
            &NpmConfig {
                mode: NpmMode::Postinstall,
                name: Some("{{ .ProjectName }}".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.contains("template expression"), "{err}");
    }

    #[test]
    fn static_registry_defaults_trims_and_rejects_template() {
        use anodizer_core::config::NpmConfig;
        let def = super::static_registry(&NpmConfig::default()).expect("default registry");
        assert!(
            def.contains("registry.npmjs.org"),
            "default is public npm: {def}"
        );
        // Explicit value has its trailing slash trimmed.
        assert_eq!(
            super::static_registry(&NpmConfig {
                registry: Some("https://npm.internal.example/".into()),
                ..Default::default()
            }),
            Some("https://npm.internal.example".to_string())
        );
        // Templated registry → unresolvable host → fail closed.
        assert_eq!(
            super::static_registry(&NpmConfig {
                registry: Some("https://{{ .Env.REG }}/".into()),
                ..Default::default()
            }),
            None
        );
    }

    #[test]
    fn the_static_candidates_are_the_crates_whose_config_packs_archives() {
        use anodizer_core::config::{
            ArchiveConfig, ArchivesConfig, BuildConfig, Config, CrateConfig, NpmConfig,
            StringOrBool,
        };
        let bin = |name: &str| CrateConfig {
            name: name.into(),
            builds: Some(vec![BuildConfig {
                binary: Some(name.into()),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let mut config = Config {
            project_name: "proj".into(),
            ..Default::default()
        };
        config.crates = vec![
            CrateConfig {
                name: "lib".into(),
                builds: Some(vec![BuildConfig {
                    skip: Some(StringOrBool::Bool(true)),
                    ..Default::default()
                }]),
                ..Default::default()
            },
            CrateConfig {
                archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                    formats: Some(vec!["binary".into()]),
                    ..Default::default()
                }]),
                ..bin("bare")
            },
            bin("app"),
        ];
        let entry = NpmConfig::default();
        assert_eq!(
            super::static_entry_crate_candidates(&config, &entry),
            ["app"],
            "a library and a crate that writes no archive pack no npm package"
        );
        let named = NpmConfig {
            ids: Some(vec!["lib".into(), "app".into()]),
            ..Default::default()
        };
        assert_eq!(
            super::static_entry_crate_candidates(&config, &named),
            ["app"],
            "a named crate that packs nothing is passed over"
        );
        config.crates.clear();
        assert_eq!(
            super::static_entry_crate_candidates(&config, &entry),
            ["proj"]
        );
    }

    #[test]
    fn missing_version_is_absent_not_indeterminate() {
        let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
        // An unmatched route 404s: a definitive absence, distinct from an
        // unreachable registry, so the probe reports Ok(false) not Err.
        let (addr, _log) = spawn_scripted_responder(Vec::new());
        assert!(
            !version_visible_on_registry(
                &format!("http://{addr}"),
                "app",
                "9.9.9",
                &policy(),
                None,
                &logger(),
            )
            .unwrap()
        );
    }
}
