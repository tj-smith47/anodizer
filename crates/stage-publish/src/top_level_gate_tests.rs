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

/// The top-level keys that hold other config blocks rather than an entry of
/// their own: each crate's config, the defaults, and the workspaces. Their
/// gates are placed by the crate and defaults readers, so the walk stops at
/// them.
const CONTAINER_KEYS: &[&str] = &["crates", "defaults", "workspaces"];

/// Whether a schema node accepts a string: a `string` type, a type list
/// holding one, the `StringOrBool` definition, or an `anyOf` alternative
/// that does.
fn accepts_a_string(field: &serde_json::Value) -> bool {
    let one = |s: &serde_json::Value| {
        s["type"] == "string"
            || s["type"]
                .as_array()
                .is_some_and(|t| t.iter().any(|t| t == "string"))
            || s["$ref"] == "#/definitions/StringOrBool"
    };
    one(field)
        || field["anyOf"]
            .as_array()
            .is_some_and(|alts| alts.iter().any(one))
}

/// Whether `field`, or any block it holds at any depth, carries a template
/// gate: the walk follows each `$ref` into its definition (once), and every
/// `properties`, `items`, `anyOf`, `oneOf`, `allOf` and
/// `additionalProperties` below it.
fn holds_a_template_gate(schema: &serde_json::Value, field: &serde_json::Value) -> bool {
    use crate::crate_name_gates::GATE_KEYS;
    let definitions = &schema["definitions"];
    let mut seen: Vec<String> = Vec::new();
    let mut stack = vec![field];
    while let Some(node) = stack.pop() {
        if let Some(r) = node["$ref"].as_str() {
            let name = r.trim_start_matches("#/definitions/").to_string();
            if !seen.contains(&name) {
                stack.push(&definitions[name.as_str()]);
                seen.push(name);
            }
        }
        if let Some(props) = node["properties"].as_object() {
            if GATE_KEYS
                .iter()
                .any(|gate| props.get(*gate).is_some_and(accepts_a_string))
            {
                return true;
            }
            stack.extend(props.values());
        }
        for key in ["items", "additionalProperties"] {
            if let Some(child) = node.get(key).filter(|c| c.is_object() || c.is_array()) {
                match child {
                    serde_json::Value::Array(children) => stack.extend(children),
                    child => stack.push(child),
                }
            }
        }
        for key in ["anyOf", "oneOf", "allOf"] {
            stack.extend(node[key].as_array().into_iter().flatten());
        }
    }
    false
}

/// The top-level keys of `schema` whose block holds a template gate at any
/// depth, and the containers among them, each sorted.
fn gated_top_level_keys(schema: &serde_json::Value) -> (Vec<String>, Vec<String>) {
    let (mut containers, mut gated): (Vec<String>, Vec<String>) = schema["properties"]
        .as_object()
        .unwrap()
        .iter()
        .filter(|(_, field)| holds_a_template_gate(schema, field))
        .map(|(key, _)| key.clone())
        .partition(|key| CONTAINER_KEYS.contains(&key.as_str()));
    containers.sort();
    gated.sort();
    (gated, containers)
}

/// The keys the scope lists place, sorted, or the key placed twice.
fn placed_keys() -> Result<Vec<String>, String> {
    use crate::crate_name_gates::{
        CRATE_SCOPE_ENTRY_KEYS, OWNER_SCOPE_ENTRY_KEYS, RUN_SCOPE_ENTRY_KEYS,
    };
    let mut placed: Vec<String> = RUN_SCOPE_ENTRY_KEYS
        .iter()
        .chain(OWNER_SCOPE_ENTRY_KEYS)
        .chain(CRATE_SCOPE_ENTRY_KEYS)
        .map(|k| k.to_string())
        .collect();
    placed.sort();
    if let Some(pair) = placed.windows(2).find(|p| p[0] == p[1]) {
        return Err(format!("'{}' is in more than one scope list", pair[0]));
    }
    Ok(placed)
}

/// Whether every top-level key of `schema` holding a template gate is
/// placed in one scope list or named a container, and every container
/// holds one.
fn check_scope_placement(schema: &serde_json::Value) -> Result<(), String> {
    let placed = placed_keys()?;
    let (gated, containers) = gated_top_level_keys(schema);
    if containers != CONTAINER_KEYS {
        return Err(format!(
            "the containers holding a template gate are {containers:?}, not {CONTAINER_KEYS:?}"
        ));
    }
    if gated != placed {
        let unplaced: Vec<&String> = gated.iter().filter(|k| !placed.contains(k)).collect();
        let stale: Vec<&String> = placed.iter().filter(|k| !gated.contains(k)).collect();
        return Err(format!(
            "the top-level keys with a template gate and the keys the scope lists place differ: \
             unplaced {unplaced:?}, placed without a gate {stale:?}"
        ));
    }
    Ok(())
}

/// Every top-level config key whose block carries a template gate (`if`,
/// `skip`, `skip_upload` or `enabled` accepting a string, read from the
/// config schema at any depth: a hook block's `hooks[].if` included) is
/// placed in exactly one of the scope lists, so a new key, from any stage
/// crate, fails here until `check config` knows how its gate reads
/// `.CrateName`. The announce block, which no publisher in [`population`]
/// covers, is one of them. `crates`, `defaults` and `workspaces` are named
/// as containers.
#[test]
fn every_top_level_key_with_a_template_gate_is_placed_in_one_scope_list() {
    check_scope_placement(&anodizer_core::config::config_schema())
        .unwrap_or_else(|e| panic!("{e}"));
}

/// The walk sees a gate one level below a top-level key's own block, under a
/// property, an `items`, a `oneOf` or an `additionalProperties`, so an
/// unplaced key holding one fails the placement check.
#[test]
fn a_template_gate_one_level_below_an_unplaced_key_fails_the_placement_check() {
    let gated = serde_json::json!({
        "type": "object",
        "properties": { "if": { "type": ["string", "null"] } }
    });
    let one_level_down = [
        serde_json::json!({ "properties": { "inner": { "$ref": "#/definitions/ProbeGated" } } }),
        serde_json::json!({ "properties": { "list": { "type": "array", "items": { "$ref": "#/definitions/ProbeGated" } } } }),
        serde_json::json!({ "properties": { "one": { "oneOf": [ { "type": "null" }, { "$ref": "#/definitions/ProbeGated" } ] } } }),
        serde_json::json!({ "properties": { "map": { "type": "object", "additionalProperties": { "$ref": "#/definitions/ProbeGated" } } } }),
    ];
    for block in one_level_down {
        let mut schema = anodizer_core::config::config_schema();
        schema["definitions"]["ProbeGated"] = gated.clone();
        schema["definitions"]["ProbeBlock"] = block.clone();
        schema["properties"]["probe_block"] = serde_json::json!({ "anyOf": [ { "$ref": "#/definitions/ProbeBlock" }, { "type": "null" } ] });
        let err = check_scope_placement(&schema)
            .expect_err(&format!("a gate under {block} must fail the check"));
        assert!(err.contains("unplaced [\"probe_block\"]"), "{err}");
    }
    // The same block with no gate below it passes.
    let mut schema = anodizer_core::config::config_schema();
    schema["definitions"]["ProbeBlock"] = serde_json::json!({
        "properties": { "inner": { "type": "object", "properties": { "cmd": { "type": "string" } } } }
    });
    schema["properties"]["probe_block"] = serde_json::json!({ "$ref": "#/definitions/ProbeBlock" });
    check_scope_placement(&schema).unwrap_or_else(|e| panic!("{e}"));
}

/// A `.CrateName` gate on a root hook lane's hook, or on a `run_once`
/// `before_publish` hook, renders in the run's scope outside a per-crate
/// config, so `check config` names it by its key; a per-artifact
/// `before_publish` hook reads its artifact's crate and is not named, and a
/// per-crate config is not warned. A `tag.tag_pre_hooks` /
/// `tag.tag_post_hooks` gate is named in every mode, since `anodizer tag`
/// sets no crate name.
#[test]
fn a_crate_name_gate_on_a_root_hook_is_named_by_its_key_outside_a_per_crate_config() {
    use crate::crate_name_gates::crate_name_gate_warnings;
    use anodizer_core::config::{HookEntry, HooksConfig, StructuredHook};
    let gate = r#"{{ eq .CrateName "app" }}"#;
    let block = |run_once: bool| HooksConfig {
        hooks: Some(vec![
            HookEntry::Simple("echo plain".to_string()),
            HookEntry::Structured(StructuredHook {
                cmd: "echo gated".to_string(),
                if_condition: Some(gate.to_string()),
                run_once,
                ..Default::default()
            }),
        ]),
        ..Default::default()
    };
    for mode in SCOPE_MODES {
        let mut config = owner_app_config(mode);
        config.before = Some(block(false));
        config.after = Some(block(false));
        config.on_error = Some(block(false));
        config.always = Some(block(false));
        let mut per_artifact = block(false);
        let mut once = block(true);
        per_artifact
            .hooks
            .as_mut()
            .unwrap()
            .extend(once.hooks.take().unwrap());
        config.before_publish = Some(per_artifact);
        config.tag = Some(anodizer_core::config::TagConfig {
            tag_pre_hooks: block(false).hooks,
            tag_post_hooks: block(false).hooks,
            ..Default::default()
        });
        let warnings = crate_name_gate_warnings(&config);
        let tag_line = |list: &str| {
            format!(
                "top-level tag.{list}[1]: its if gate reads .CrateName, which `anodizer tag` \
                 does not set, so the gate never matches"
            )
        };
        let tag_lines = vec![tag_line("tag_pre_hooks"), tag_line("tag_post_hooks")];
        if mode == "per-crate" {
            assert_eq!(warnings, tag_lines, "{mode}");
            continue;
        }
        let line = |path: &str| {
            format!(
                "top-level {path}: its if gate reads .CrateName, which is empty outside a \
                 per-crate config, so the gate never matches"
            )
        };
        let mut want = tag_lines;
        want.extend([
            line("after.hooks[1]"),
            line("always.hooks[1]"),
            line("before.hooks[1]"),
            line("on_error.hooks[1]"),
            line("before_publish.hooks[3]"),
        ]);
        assert_eq!(warnings, want, "{mode}");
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
    // The page's other `Warning ` line is `check config`'s, held by
    // `a_crate_inheriting_a_version_above_its_config_is_refused_alike_by_tag_bump_and_check`.
    assert_eq!(quoted.len(), 2, "advanced/monorepo.md quotes {quoted:?}");
    let quoted: Vec<String> = quoted
        .into_iter()
        .filter(|m| m.contains("no release tag"))
        .collect();
    assert_eq!(produced, quoted);
}

/// The announce block's own gates and each channel's `enabled` are read in
/// the run's scope outside a per-crate config, so `check config` names a
/// `.CrateName` read in any of them; a per-crate config reads them in each
/// crate's pass and is not warned. `.Env.CrateName` reads no crate name.
#[test]
fn a_crate_name_gate_on_the_announce_block_or_a_channel_is_named_outside_a_per_crate_config() {
    use crate::crate_name_gates::crate_name_gate_warnings;
    use anodizer_core::config::{AnnounceConfig, SlackAnnounce, StringOrBool};
    let gate = r#"{{ eq .CrateName "app" }}"#;
    for mode in SCOPE_MODES {
        let mut config = owner_app_config(mode);
        config.announce = Some(AnnounceConfig {
            skip: Some(StringOrBool::String(gate.to_string())),
            slack: Some(SlackAnnounce {
                enabled: Some(StringOrBool::String(gate.to_string())),
                ..Default::default()
            }),
            discord: Some(anodizer_core::config::DiscordAnnounce {
                enabled: Some(StringOrBool::String(
                    r#"{{ eq .Env.CrateName "app" }}"#.to_string(),
                )),
                ..Default::default()
            }),
            ..Default::default()
        });
        let warnings = crate_name_gate_warnings(&config);
        if mode == "per-crate" {
            assert!(warnings.is_empty(), "{mode}: {warnings:?}");
            continue;
        }
        assert_eq!(
            warnings,
            vec![
                "top-level announce: its skip gate reads .CrateName, which is empty outside a \
                 per-crate config, so the gate never matches"
                    .to_string(),
                "top-level announce.slack: its enabled gate reads .CrateName, which is empty \
                 outside a per-crate config, so the gate never matches"
                    .to_string(),
            ],
            "{mode}"
        );
    }
}

/// A packed entry gated on `.CrateName` in a repository of several crates
/// that share one version is named with the owner its gate reads, the one
/// [`anodizer_core::crate_scope::packing_entry_owner`] gives the plan and the
/// publish; a single crate and a per-crate config get no note.
#[test]
fn a_crate_name_gate_on_a_packed_entry_names_the_owner_it_reads_in_every_config_mode() {
    use crate::crate_name_gates::packed_owner_gate_notes;
    let repo = two_family_repo();
    for mode in SCOPE_MODES {
        let mut config = owner_app_config(mode);
        config.npms = Some(vec![NpmConfig {
            ids: Some(vec!["app".to_string()]),
            if_condition: Some(r#"{{ eq .CrateName "app" }}"#.to_string()),
            ..Default::default()
        }]);
        config.pypis = Some(vec![PypiConfig {
            if_condition: Some(r#"{{ eq .Env.CrateName "app" }}"#.to_string()),
            ..Default::default()
        }]);
        let ctx: Context = scope_mode_ctx(repo.path(), config, ContextOptions::default());
        let notes = packed_owner_gate_notes(&ctx);
        if mode != "lockstep" {
            assert!(notes.is_empty(), "{mode}: {notes:?}");
            continue;
        }
        assert_eq!(
            notes,
            vec![
                "top-level npms[0]: its if gate reads .CrateName, which names the crate whose \
                 artifacts the entry packs: 'app' in a run of every crate, and under --crate \
                 the first selected crate that packs them"
                    .to_string()
            ]
        );
    }
}
