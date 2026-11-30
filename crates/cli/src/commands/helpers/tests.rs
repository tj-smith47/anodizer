use super::*;
use anodizer_core::artifact::ArtifactKind;
use anodizer_core::config::{ChangelogConfig, CrateConfig, SignConfig};
use anodizer_core::config::{Config, ForceTokenKind, WorkspaceConfig};
use anodizer_core::context::Context;
use anodizer_core::context::ContextOptions;
use anodizer_core::log::StageLogger;
use anodizer_core::scm::ScmTokenType;
use std::path::{Path, PathBuf};

/// `Config.variables` is stored as a `BTreeMap` so iteration is
/// always sorted by key. The determinism harness fingerprints
/// `dist/config.yaml`, so two runs in the same workspace must emit
/// byte-identical YAML. `write_effective_config` is expected to route
/// the serialized config through `sort_yaml_mapping`, alphabetising the
/// keys of every mapping (top-level AND nested). Without that, the
/// `variables:` block's emit order drifts even though the source map
/// is sorted.
#[test]
fn write_effective_config_emits_sorted_keys() {
    use std::collections::BTreeMap;
    let tmp = tempfile::tempdir().unwrap();
    let mut variables = BTreeMap::new();
    // Insert in deliberately non-alphabetical order — the BTreeMap's
    // sorted iteration normalises this for the input side; the test
    // still verifies that `sort_yaml_mapping` sorts NESTED maps too.
    variables.insert("zeta".to_string(), "1".to_string());
    variables.insert("alpha".to_string(), "2".to_string());
    variables.insert("mu".to_string(), "3".to_string());
    variables.insert("beta".to_string(), "4".to_string());
    variables.insert("nu".to_string(), "5".to_string());
    let config = Config {
        project_name: "anodizer".to_string(),
        dist: tmp.path().to_path_buf(),
        variables: Some(variables),
        ..Default::default()
    };
    let log = StageLogger::new("test", anodizer_core::log::Verbosity::Quiet);

    let mut variables_reversed = BTreeMap::new();
    for key in ["nu", "beta", "mu", "alpha", "zeta"] {
        let v = match key {
            "zeta" => "1",
            "alpha" => "2",
            "mu" => "3",
            "beta" => "4",
            "nu" => "5",
            _ => unreachable!(),
        };
        variables_reversed.insert(key.to_string(), v.to_string());
    }
    let config_reversed = Config {
        variables: Some(variables_reversed),
        ..config.clone()
    };

    write_effective_config(&config, &log).expect("first write");
    let yaml1 = std::fs::read_to_string(tmp.path().join("config.yaml")).unwrap();
    // Second write into the same dist with reversed-insertion variables.
    write_effective_config(&config_reversed, &log).expect("second write");
    let yaml2 = std::fs::read_to_string(tmp.path().join("config.yaml")).unwrap();
    assert_eq!(
        yaml1, yaml2,
        "two write_effective_config calls with identical input keys \
             must produce byte-identical YAML regardless of HashMap \
             insertion order (HashMap-iteration drift would fail this)"
    );

    // And the variables block keys must be alphabetical.
    let var_block_lines: Vec<&str> = yaml1
        .lines()
        .skip_while(|l| !l.starts_with("variables:"))
        .skip(1)
        .take_while(|l| l.starts_with("  ") || l.starts_with('\t'))
        .collect();
    let keys: Vec<&str> = var_block_lines
        .iter()
        .filter_map(|l| l.trim().split(':').next())
        .collect();
    assert_eq!(
        keys,
        vec!["alpha", "beta", "mu", "nu", "zeta"],
        "variables: keys must be emitted in alphabetical order; got {:?} \
             from yaml:\n{}",
        keys,
        yaml1,
    );
}

/// Recursive guard: the harness's drift channel is most often a *nested*
/// HashMap (e.g. `docker.labels`, `nfpm.dependencies`,
/// `announce.<flavour>.headers`). `sort_yaml_mapping` must descend into
/// sub-mappings AND into sequences-of-mappings. Hand-crafted
/// `serde_yaml_ng::Value` to exercise both axes.
#[test]
fn sort_yaml_mapping_recurses_into_nested_maps_and_sequences() {
    let yaml = "\
top:
  z: 1
  a: 2
list:
  - inner_z: 1
    inner_a: 2
  - solo: 3
";
    let mut value: serde_yaml_ng::Value = serde_yaml_ng::from_str(yaml).unwrap();
    sort_yaml_mapping(&mut value);
    let out = serde_yaml_ng::to_string(&value).unwrap();
    // Top-level keys: list comes before top alphabetically.
    let first_line = out.lines().next().unwrap();
    assert!(
        first_line.starts_with("list:"),
        "top-level keys must be sorted alphabetically; got {out:?}"
    );
    // Sub-mapping under `top:` must be sorted (a before z).
    let top_pos = out.find("top:").unwrap();
    let top_block = &out[top_pos..];
    let a_pos = top_block.find("a:").expect("a: present");
    let z_pos = top_block.find("z:").expect("z: present");
    assert!(
        a_pos < z_pos,
        "nested mapping under `top:` must be sorted; got {out:?}"
    );
    // Sub-mapping inside the first list element must also be sorted.
    let list_pos = out.find("list:").unwrap();
    let list_block = &out[list_pos..];
    let inner_a = list_block.find("inner_a:").expect("inner_a: present");
    let inner_z = list_block.find("inner_z:").expect("inner_z: present");
    assert!(
        inner_a < inner_z,
        "nested mapping inside a sequence element must be sorted; got {out:?}"
    );
}

fn make_crate(name: &str) -> CrateConfig {
    CrateConfig {
        name: name.to_string(),
        path: ".".to_string(),
        tag_template: Some(format!("{}-v{{{{ .Version }}}}", name)),
        ..Default::default()
    }
}

#[test]
fn test_apply_workspace_overlay_replaces_crates() {
    let mut config = Config {
        project_name: "test".to_string(),
        crates: vec![make_crate("original")],
        ..Default::default()
    };
    let ws = WorkspaceConfig {
        name: "ws".to_string(),
        crates: vec![make_crate("ws-crate")],
        ..Default::default()
    };

    apply_workspace_overlay(&mut config, &ws);
    assert_eq!(config.crates.len(), 1);
    assert_eq!(config.crates[0].name, "ws-crate");
}

#[test]
fn test_apply_workspace_overlay_clears_workspaces() {
    // The overlaid run IS the chosen workspace: sibling workspaces must
    // drop out of the universe, or every stage's "empty selection = all"
    // scan (and `check config --workspace X`) would still see sibling
    // crates under X's overlay.
    let ws_a = WorkspaceConfig {
        name: "ws-a".to_string(),
        crates: vec![make_crate("a-crate")],
        ..Default::default()
    };
    let ws_b = WorkspaceConfig {
        name: "ws-b".to_string(),
        crates: vec![make_crate("b-crate")],
        ..Default::default()
    };
    let mut config = Config {
        project_name: "test".to_string(),
        workspaces: Some(vec![ws_a.clone(), ws_b]),
        ..Default::default()
    };

    apply_workspace_overlay(&mut config, &ws_a);
    assert!(
        config.workspaces.is_none(),
        "overlay must clear config.workspaces"
    );
    let universe: Vec<&str> = config
        .crate_universe()
        .into_iter()
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(
        universe,
        vec!["a-crate"],
        "post-overlay universe must contain ONLY the chosen workspace's crates"
    );
}

#[test]
fn test_workspace_containing_crate_resolves_and_shadows() {
    let config = Config {
        project_name: "test".to_string(),
        crates: vec![make_crate("top"), make_crate("shadowed")],
        workspaces: Some(vec![WorkspaceConfig {
            name: "ws".to_string(),
            crates: vec![make_crate("member"), make_crate("shadowed")],
            ..Default::default()
        }]),
        ..Default::default()
    };

    assert_eq!(
        workspace_containing_crate(&config, "member").map(|w| w.name.as_str()),
        Some("ws"),
        "workspace-only crate must resolve to its workspace"
    );
    assert!(
        workspace_containing_crate(&config, "top").is_none(),
        "top-level crate has no containing workspace"
    );
    assert!(
        workspace_containing_crate(&config, "shadowed").is_none(),
        "a top-level entry shadows a same-named workspace entry"
    );
    assert!(
        workspace_containing_crate(&config, "missing").is_none(),
        "unknown names resolve to no workspace"
    );
}

#[test]
fn test_apply_workspace_overlay_merges_env() {
    let mut config = Config {
        project_name: "test".to_string(),
        env: Some(vec![
            "SHARED=from-top".to_string(),
            "TOP_ONLY=top-value".to_string(),
        ]),
        ..Default::default()
    };
    let ws = WorkspaceConfig {
        name: "ws".to_string(),
        crates: vec![],
        env: Some(vec![
            "SHARED=from-ws".to_string(),
            "WS_ONLY=ws-value".to_string(),
        ]),
        ..Default::default()
    };

    apply_workspace_overlay(&mut config, &ws);
    let env = config.env.as_ref().unwrap();
    assert!(env.contains(&"TOP_ONLY=top-value".to_string()));
    assert!(env.contains(&"SHARED=from-ws".to_string()));
    assert!(env.contains(&"WS_ONLY=ws-value".to_string()));
}

#[test]
fn test_apply_workspace_overlay_replaces_signs() {
    let mut config = Config {
        project_name: "test".to_string(),
        signs: vec![SignConfig {
            cmd: Some("gpg".to_string()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let ws = WorkspaceConfig {
        name: "ws".to_string(),
        crates: vec![],
        signs: vec![SignConfig {
            cmd: Some("cosign".to_string()),
            ..Default::default()
        }],
        ..Default::default()
    };

    apply_workspace_overlay(&mut config, &ws);
    assert_eq!(config.signs.len(), 1);
    assert_eq!(config.signs[0].cmd.as_deref(), Some("cosign"));
}

#[test]
fn test_apply_workspace_overlay_replaces_changelog() {
    let mut config = Config {
        project_name: "test".to_string(),
        changelog: Some(ChangelogConfig {
            sort: Some("asc".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let ws = WorkspaceConfig {
        name: "ws".to_string(),
        crates: vec![],
        changelog: Some(ChangelogConfig {
            sort: Some("desc".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };

    apply_workspace_overlay(&mut config, &ws);
    assert_eq!(
        config.changelog.as_ref().unwrap().sort.as_deref(),
        Some("desc")
    );
}

#[test]
fn test_apply_workspace_overlay_skips_none_fields() {
    let mut config = Config {
        project_name: "test".to_string(),
        changelog: Some(ChangelogConfig {
            sort: Some("asc".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let ws = WorkspaceConfig {
        name: "ws".to_string(),
        crates: vec![],
        // changelog is None, should not overwrite
        ..Default::default()
    };

    apply_workspace_overlay(&mut config, &ws);
    // Original changelog preserved
    assert_eq!(
        config.changelog.as_ref().unwrap().sort.as_deref(),
        Some("asc")
    );
}

#[test]
fn test_load_artifacts_from_dist_valid() {
    use anodizer_core::artifact::ArtifactKind;
    use anodizer_core::context::{Context, ContextOptions};

    let dir = tempfile::TempDir::new().unwrap();
    let artifacts_json = serde_json::json!([
        {
            "kind": "binary",
            "name": "myapp",
            "path": "dist/myapp",
            "target": "x86_64-unknown-linux-gnu",
            "crate_name": "myapp",
            "metadata": {},
            "size": 4096
        },
        {
            "kind": "archive",
            "name": "myapp.tar.gz",
            "path": "dist/myapp.tar.gz",
            "target": null,
            "crate_name": "myapp",
            "metadata": {"format": "tar.gz"}
        }
    ]);
    std::fs::write(
        dir.path().join("artifacts.json"),
        serde_json::to_string_pretty(&artifacts_json).unwrap(),
    )
    .unwrap();

    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    load_artifacts_from_dist(&mut ctx, dir.path()).unwrap();

    let all = ctx.artifacts.all();
    assert_eq!(all.len(), 2);

    assert_eq!(all[0].kind, ArtifactKind::Binary);
    assert_eq!(all[0].name, "myapp");
    assert_eq!(
        all[0].size,
        Some(4096),
        "size should be preserved from JSON"
    );

    assert_eq!(all[1].kind, ArtifactKind::Archive);
    assert_eq!(all[1].name, "myapp.tar.gz");
    assert_eq!(
        all[1].metadata.get("format").map(|s| s.as_str()),
        Some("tar.gz")
    );
    assert_eq!(
        all[1].size, None,
        "size should be None when absent from JSON"
    );
}

#[test]
fn test_load_artifacts_from_dist_missing_file() {
    use anodizer_core::context::{Context, ContextOptions};

    let dir = tempfile::TempDir::new().unwrap();
    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    let result = load_artifacts_from_dist(&mut ctx, dir.path());
    assert!(result.is_err());
    let msg = result.unwrap_err().to_string();
    assert!(
        msg.contains("no artifacts manifest found"),
        "error should mention missing file: {msg}"
    );
}

#[test]
fn test_load_artifacts_from_dist_invalid_json() {
    use anodizer_core::context::{Context, ContextOptions};

    let dir = tempfile::TempDir::new().unwrap();
    std::fs::write(dir.path().join("artifacts.json"), "not valid json").unwrap();

    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    let result = load_artifacts_from_dist(&mut ctx, dir.path());
    assert!(result.is_err());
}

#[test]
fn test_load_artifacts_from_dist_unknown_kind() {
    use anodizer_core::context::{Context, ContextOptions};

    let dir = tempfile::TempDir::new().unwrap();
    let artifacts_json = serde_json::json!([
        {
            "kind": "unknown_kind",
            "name": "thing",
            "path": "dist/thing",
            "target": null,
            "crate_name": "myapp",
            "metadata": {}
        }
    ]);
    std::fs::write(
        dir.path().join("artifacts.json"),
        serde_json::to_string_pretty(&artifacts_json).unwrap(),
    )
    .unwrap();

    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    let result = load_artifacts_from_dist(&mut ctx, dir.path());
    assert!(result.is_err());
    // The chain: the loader names the manifest it could not parse, the parser
    // names the kind it did not recognise.
    let msg = format!("{:#}", result.unwrap_err());
    assert!(
        msg.contains("unknown artifact kind"),
        "error should mention unknown kind: {msg}"
    );
}

#[test]
fn test_load_artifacts_from_dist_roundtrip() {
    use anodizer_core::artifact::{Artifact, ArtifactKind, ArtifactRegistry};
    use anodizer_core::context::{Context, ContextOptions};

    // Build an artifact registry, serialize, write, then load back
    let mut registry = ArtifactRegistry::new();
    registry.add(Artifact {
        kind: ArtifactKind::Checksum,
        name: String::new(),
        path: std::path::PathBuf::from("dist/checksums.txt"),
        target: None,
        crate_name: "myapp".to_string(),
        metadata: Default::default(),
        size: Some(256),
    });
    registry.add(Artifact {
        kind: ArtifactKind::Binary,
        name: String::new(),
        path: std::path::PathBuf::from("dist/myapp"),
        target: Some("aarch64-apple-darwin".to_string()),
        crate_name: "myapp".to_string(),
        metadata: Default::default(),
        size: None,
    });

    let json_val = registry.to_artifacts_json().unwrap();
    let json_str = serde_json::to_string_pretty(&json_val).unwrap();

    let dir = tempfile::TempDir::new().unwrap();
    std::fs::write(dir.path().join("artifacts.json"), &json_str).unwrap();

    let config = Config::default();
    let mut ctx = Context::new(config, ContextOptions::default());
    load_artifacts_from_dist(&mut ctx, dir.path()).unwrap();

    let loaded = ctx.artifacts.all();
    assert_eq!(loaded.len(), 2);

    // `to_artifacts_json` emits a stable sort on (kind, target,
    // crate_name, name, path) to keep `dist/artifacts.json` byte-
    // identical across runs regardless of registration order, so the
    // round-tripped order is Binary (kind="binary") before Checksum
    // (kind="checksum") whatever the insertion order.
    assert_eq!(loaded[0].kind, ArtifactKind::Binary);
    assert_eq!(loaded[0].name, "myapp");
    assert_eq!(loaded[0].target.as_deref(), Some("aarch64-apple-darwin"));
    assert_eq!(loaded[0].size, None);

    assert_eq!(loaded[1].kind, ArtifactKind::Checksum);
    assert_eq!(loaded[1].name, "checksums.txt");
    assert_eq!(loaded[1].size, Some(256));
}

/// Build a `Context` whose `EnvSource` is a closed `MapEnvSource` carrying
/// the supplied `(key, value)` fixtures. Routes `resolve_scm_token_type`'s
/// env reads through the injected map so each test drives a hermetic
/// branch without touching process env.
fn ctx_with_env(config: &Config, env: &[(&str, &str)]) -> Context {
    ctx_with_env_inner(config, env, None)
}

fn ctx_with_env_and_cli_token(config: &Config, env: &[(&str, &str)], cli_token: &str) -> Context {
    ctx_with_env_inner(config, env, Some(cli_token.to_string()))
}

fn ctx_with_env_inner(config: &Config, env: &[(&str, &str)], cli_token: Option<String>) -> Context {
    let opts = ContextOptions {
        token: cli_token,
        ..Default::default()
    };
    let mut ctx = Context::new(config.clone(), opts);
    let mut map = anodizer_core::env_source::MapEnvSource::new();
    for (k, v) in env {
        map.set(*k, *v);
    }
    ctx.set_env_source(map);
    ctx
}

#[test]
fn test_resolve_scm_token_type_default_is_github() {
    let config = Config::default();
    let mut ctx = ctx_with_env(&config, &[]);
    resolve_scm_token_type(&mut ctx, &config).expect("resolve the run token");

    assert_eq!(ctx.token_type, ScmTokenType::GitHub);
    assert!(ctx.options.token.is_none());
}

#[test]
fn test_resolve_scm_token_type_force_gitlab() {
    let config = Config {
        force_token: Some(ForceTokenKind::GitLab),
        ..Default::default()
    };
    let mut ctx = ctx_with_env(&config, &[("GITLAB_TOKEN", "glpat-test123")]);
    resolve_scm_token_type(&mut ctx, &config).expect("resolve the run token");

    assert_eq!(ctx.token_type, ScmTokenType::GitLab);
    assert_eq!(ctx.options.token.as_deref(), Some("glpat-test123"));
}

#[test]
fn test_resolve_scm_token_type_force_gitea() {
    let config = Config {
        force_token: Some(ForceTokenKind::Gitea),
        ..Default::default()
    };
    let mut ctx = ctx_with_env(&config, &[("GITEA_TOKEN", "gitea-tok")]);
    resolve_scm_token_type(&mut ctx, &config).expect("resolve the run token");

    assert_eq!(ctx.token_type, ScmTokenType::Gitea);
    assert_eq!(ctx.options.token.as_deref(), Some("gitea-tok"));
}

#[test]
fn test_resolve_scm_token_type_env_gitlab_detected() {
    let config = Config::default();
    let mut ctx = ctx_with_env(&config, &[("GITLAB_TOKEN", "glpat-env")]);
    resolve_scm_token_type(&mut ctx, &config).expect("resolve the run token");

    assert_eq!(ctx.token_type, ScmTokenType::GitLab);
    assert_eq!(ctx.options.token.as_deref(), Some("glpat-env"));
}

#[test]
fn test_resolve_scm_token_type_env_gitea_detected() {
    let config = Config::default();
    let mut ctx = ctx_with_env(&config, &[("GITEA_TOKEN", "gitea-env")]);
    resolve_scm_token_type(&mut ctx, &config).expect("resolve the run token");

    assert_eq!(ctx.token_type, ScmTokenType::Gitea);
    assert_eq!(ctx.options.token.as_deref(), Some("gitea-env"));
}

#[test]
fn test_resolve_scm_token_type_github_token_from_env() {
    let config = Config::default();
    let mut ctx = ctx_with_env(&config, &[("GITHUB_TOKEN", "ghp-from-env")]);
    resolve_scm_token_type(&mut ctx, &config).expect("resolve the run token");

    assert_eq!(ctx.token_type, ScmTokenType::GitHub);
    assert_eq!(ctx.options.token.as_deref(), Some("ghp-from-env"));
}

#[test]
fn test_resolve_scm_token_type_anodizer_github_token_takes_precedence() {
    let config = Config::default();
    let mut ctx = ctx_with_env(
        &config,
        &[
            ("ANODIZER_GITHUB_TOKEN", "anodizer-tok"),
            ("GITHUB_TOKEN", "gh-tok"),
        ],
    );
    resolve_scm_token_type(&mut ctx, &config).expect("resolve the run token");

    assert_eq!(ctx.token_type, ScmTokenType::GitHub);
    assert_eq!(
        ctx.options.token.as_deref(),
        Some("anodizer-tok"),
        "ANODIZER_GITHUB_TOKEN should take precedence over GITHUB_TOKEN"
    );
}

#[test]
fn test_resolve_scm_token_type_cli_token_preserved() {
    let config = Config::default();
    let mut ctx = ctx_with_env_and_cli_token(&config, &[("GITHUB_TOKEN", "from-env")], "from-cli");
    resolve_scm_token_type(&mut ctx, &config).expect("resolve the run token");

    assert_eq!(ctx.token_type, ScmTokenType::GitHub);
    assert_eq!(
        ctx.options.token.as_deref(),
        Some("from-cli"),
        "CLI --token flag should not be overwritten by env var"
    );
}

#[test]
fn test_resolve_scm_token_type_force_overrides_env_detection() {
    // GITLAB_TOKEN is set, but force_token says GitHub.
    let config = Config {
        force_token: Some(ForceTokenKind::GitHub),
        ..Default::default()
    };
    let mut ctx = ctx_with_env(&config, &[("GITLAB_TOKEN", "glpat-ignored")]);
    resolve_scm_token_type(&mut ctx, &config).expect("resolve the run token");

    assert_eq!(
        ctx.token_type,
        ScmTokenType::GitHub,
        "force_token should override env-based detection"
    );
    assert!(
        ctx.options.token.is_none(),
        "no GitHub token env var set, so token should remain None"
    );
}

#[test]
fn test_resolve_scm_token_type_gitlab_priority_over_gitea() {
    let config = Config::default();
    let mut ctx = ctx_with_env(
        &config,
        &[("GITLAB_TOKEN", "gl-tok"), ("GITEA_TOKEN", "gt-tok")],
    );
    resolve_scm_token_type(&mut ctx, &config).expect("resolve the run token");

    assert_eq!(
        ctx.token_type,
        ScmTokenType::GitLab,
        "GITLAB_TOKEN should be checked before GITEA_TOKEN"
    );
    assert_eq!(ctx.options.token.as_deref(), Some("gl-tok"));
}

#[test]
fn test_resolve_scm_token_type_anodizer_force_token_env_gitlab() {
    let config = Config::default();
    let mut ctx = ctx_with_env(
        &config,
        &[
            ("ANODIZER_FORCE_TOKEN", "gitlab"),
            ("GITLAB_TOKEN", "glpat-env"),
        ],
    );
    resolve_scm_token_type(&mut ctx, &config).expect("resolve the run token");

    assert_eq!(
        ctx.token_type,
        ScmTokenType::GitLab,
        "ANODIZER_FORCE_TOKEN=gitlab should force GitLab"
    );
    assert_eq!(ctx.options.token.as_deref(), Some("glpat-env"));
}

#[test]
fn test_resolve_scm_token_type_anodizer_force_token_env_github() {
    let config = Config::default();
    let mut ctx = ctx_with_env(
        &config,
        &[
            ("ANODIZER_FORCE_TOKEN", "github"),
            ("GITLAB_TOKEN", "glpat-ignored"),
            ("GITHUB_TOKEN", "ghp-forced"),
        ],
    );
    resolve_scm_token_type(&mut ctx, &config).expect("resolve the run token");

    assert_eq!(
        ctx.token_type,
        ScmTokenType::GitHub,
        "ANODIZER_FORCE_TOKEN=github should override GITLAB_TOKEN detection"
    );
    assert_eq!(ctx.options.token.as_deref(), Some("ghp-forced"));
}

#[test]
fn test_resolve_scm_token_type_reads_the_compat_force_token_alias() {
    let config = Config::default();
    let mut ctx = ctx_with_env(
        &config,
        &[
            ("GORELEASER_FORCE_TOKEN", "gitea"),
            ("GITEA_TOKEN", "gitea-compat"),
        ],
    );
    resolve_scm_token_type(&mut ctx, &config).expect("resolve the run token");

    assert_eq!(
        ctx.token_type,
        ScmTokenType::Gitea,
        "GORELEASER_FORCE_TOKEN should work as compat fallback"
    );
    assert_eq!(ctx.options.token.as_deref(), Some("gitea-compat"));
}

#[test]
fn test_resolve_scm_token_type_anodizer_force_token_overrides_the_compat_alias() {
    let config = Config::default();
    let mut ctx = ctx_with_env(
        &config,
        &[
            ("ANODIZER_FORCE_TOKEN", "github"),
            ("GORELEASER_FORCE_TOKEN", "gitlab"),
            ("GITHUB_TOKEN", "ghp-wins"),
            ("GITLAB_TOKEN", "glpat-loses"),
        ],
    );
    resolve_scm_token_type(&mut ctx, &config).expect("resolve the run token");

    assert_eq!(
        ctx.token_type,
        ScmTokenType::GitHub,
        "ANODIZER_FORCE_TOKEN should take precedence over GORELEASER_FORCE_TOKEN"
    );
    assert_eq!(ctx.options.token.as_deref(), Some("ghp-wins"));
}

#[test]
fn test_resolve_scm_token_type_config_force_token_overrides_env() {
    let config = Config {
        force_token: Some(ForceTokenKind::GitHub),
        ..Default::default()
    };
    let mut ctx = ctx_with_env(
        &config,
        &[
            ("ANODIZER_FORCE_TOKEN", "gitlab"),
            ("GITHUB_TOKEN", "ghp-config"),
        ],
    );
    resolve_scm_token_type(&mut ctx, &config).expect("resolve the run token");

    assert_eq!(
        ctx.token_type,
        ScmTokenType::GitHub,
        "config.force_token should override ANODIZER_FORCE_TOKEN env var"
    );
    assert_eq!(ctx.options.token.as_deref(), Some("ghp-config"));
}

#[test]
fn test_resolve_scm_token_type_invalid_force_token_env_ignored() {
    let config = Config::default();
    let mut ctx = ctx_with_env(
        &config,
        &[
            ("ANODIZER_FORCE_TOKEN", "invalid"),
            ("GITLAB_TOKEN", "glpat-detected"),
        ],
    );
    resolve_scm_token_type(&mut ctx, &config).expect("resolve the run token");

    assert_eq!(
        ctx.token_type,
        ScmTokenType::GitLab,
        "invalid ANODIZER_FORCE_TOKEN should fall back to env detection"
    );
    assert_eq!(ctx.options.token.as_deref(), Some("glpat-detected"));
}

#[test]
fn test_collect_build_targets_per_build_overrides_defaults() {
    use anodizer_core::config::{BuildConfig, Defaults};

    let config = Config {
        project_name: "test".to_string(),
        defaults: Some(Defaults {
            targets: Some(vec!["a".to_string(), "b".to_string()]),
            ..Default::default()
        }),
        crates: vec![CrateConfig {
            name: "k1".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ Version }}".to_string()),
            builds: Some(vec![BuildConfig {
                binary: Some("k1".to_string()),
                targets: Some(vec!["c".to_string()]),
                ..Default::default()
            }]),
            ..Default::default()
        }],
        ..Default::default()
    };
    let result = collect_build_targets(&config, &[]);
    assert_eq!(
        result,
        vec!["c".to_string()],
        "per-build targets should REPLACE defaults.targets",
    );
}

#[test]
fn test_collect_build_targets_per_build_none_falls_back_to_defaults() {
    use anodizer_core::config::{BuildConfig, Defaults};

    let config = Config {
        project_name: "test".to_string(),
        defaults: Some(Defaults {
            targets: Some(vec!["a".to_string(), "b".to_string()]),
            ..Default::default()
        }),
        crates: vec![CrateConfig {
            name: "k1".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ Version }}".to_string()),
            builds: Some(vec![BuildConfig {
                binary: Some("k1".to_string()),
                targets: None, // not set; should inherit defaults
                ..Default::default()
            }]),
            ..Default::default()
        }],
        ..Default::default()
    };
    let result = collect_build_targets(&config, &[]);
    assert_eq!(
        result,
        vec!["a".to_string(), "b".to_string()],
        "build with targets=None should inherit defaults.targets",
    );
}

#[test]
fn test_collect_build_targets_no_bin_crate_contributes_nothing() {
    use anodizer_core::config::Defaults;

    // A crate with no `builds:` and no `--bin` named after itself (path="."
    // resolves to package "anodizer", and "lib" is no package) compiles nothing in the
    // planner, so it must contribute no targets — even though defaults.targets
    // is set. Reporting the defaults here would over-report against the build.
    let config = Config {
        project_name: "test".to_string(),
        defaults: Some(Defaults {
            targets: Some(vec!["a".to_string(), "b".to_string()]),
            ..Default::default()
        }),
        crates: vec![CrateConfig {
            name: "lib".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ Version }}".to_string()),
            ..Default::default()
        }],
        ..Default::default()
    };
    assert!(
        collect_build_targets(&config, &[]).is_empty(),
        "a no-bin/no-builds crate builds nothing, so contributes no targets",
    );
}

#[test]
fn test_collect_build_targets_unset_defaults_falls_back_to_canonical_set() {
    use anodizer_core::config::BuildConfig;

    // A producing build with targets=None and NO defaults.targets inherits
    // the canonical DEFAULT_TARGETS set the planner compiles over. This is
    // the fallback the cross-toolchain self-report and
    // host filter rely on. An explicit `binary` clears the compile/artifact
    // gate so the build produces (a `binary: None` build on a crate with no
    // `--bin` would correctly compile nothing under the planner's gate).
    let config = Config {
        project_name: "test".to_string(),
        crates: vec![CrateConfig {
            name: "k1".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ Version }}".to_string()),
            builds: Some(vec![BuildConfig {
                binary: Some("k1".to_string()),
                targets: None,
                ..Default::default()
            }]),
            ..Default::default()
        }],
        ..Default::default()
    };
    let result = collect_build_targets(&config, &[]);
    let expected: Vec<String> = anodizer_core::target::DEFAULT_TARGETS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    assert_eq!(
        result, expected,
        "targets=None with no defaults must fall back to DEFAULT_TARGETS",
    );
}

#[test]
fn test_merge_env_with_defaults_both_none_yields_none() {
    assert!(merge_env_with_defaults(None, None).is_none());
}

#[test]
fn test_merge_env_with_defaults_only_defaults_yields_defaults() {
    let d = vec!["FOO=defaults".to_string()];
    let merged = merge_env_with_defaults(Some(&d), None).unwrap();
    assert_eq!(merged, vec!["FOO=defaults".to_string()]);
}

#[test]
fn test_merge_env_with_defaults_only_config_yields_config() {
    let c = vec!["BAR=top".to_string()];
    let merged = merge_env_with_defaults(None, Some(&c)).unwrap();
    assert_eq!(merged, vec!["BAR=top".to_string()]);
}

#[test]
fn test_merge_env_with_defaults_disjoint_keys_concat() {
    // defaults.env contributes when no per-config entry shadows it.
    let d = vec!["FOO=defaults".to_string()];
    let c = vec!["BAR=top".to_string()];
    let merged = merge_env_with_defaults(Some(&d), Some(&c)).unwrap();
    assert_eq!(
        merged,
        vec!["FOO=defaults".to_string(), "BAR=top".to_string()]
    );
}

#[test]
fn test_merge_env_with_defaults_top_level_wins_on_collision() {
    // Defaults provide FOO=a, top-level overrides with FOO=b.
    // Order is defaults-first so the per-key last-write-wins inside
    // setup_env produces FOO=b.
    let d = vec!["FOO=a".to_string()];
    let c = vec!["FOO=b".to_string()];
    let merged = merge_env_with_defaults(Some(&d), Some(&c)).unwrap();
    // Both entries appear; the consumer (setup_env) iterates in order
    // and the last write to a key wins.
    assert_eq!(merged.len(), 2);
    assert_eq!(merged[0], "FOO=a");
    assert_eq!(merged[1], "FOO=b");
}

use anodizer_core::config::Defaults;

/// `setup_env` mutates process env via the
/// `set_env_var_single_threaded` path so child commands (docker /
/// rustup / git hooks) inherit user-supplied entries. These two
/// tests assert the template-context wiring only — they never
/// observe the process-env side effect, and the fixture keys
/// (`DEFAULTS_ENV_*`) are uniquely shaped so accidental cross-test
/// reads of the same key are vanishingly unlikely.
#[test]
fn test_setup_env_inherits_defaults_env_when_crate_unset() {
    let config = Config {
        defaults: Some(Defaults {
            env: Some(vec!["DEFAULTS_ENV_INHERITED=defaults".to_string()]),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut ctx = Context::new(config.clone(), ContextOptions::default());
    let log = anodizer_core::log::StageLogger::new("test", anodizer_core::log::Verbosity::Quiet);
    setup_env(&mut ctx, &config, &log).expect("setup_env should succeed");
    assert_eq!(
        ctx.template_vars()
            .all_config_env()
            .get("DEFAULTS_ENV_INHERITED")
            .map(|s| s.as_str()),
        Some("defaults"),
        "defaults.env entry should populate the template context",
    );
}

#[test]
fn test_setup_env_top_level_env_wins_over_defaults_env() {
    let config = Config {
        defaults: Some(Defaults {
            env: Some(vec!["DEFAULTS_ENV_OVERRIDE=a".to_string()]),
            ..Default::default()
        }),
        env: Some(vec!["DEFAULTS_ENV_OVERRIDE=b".to_string()]),
        ..Default::default()
    };
    let mut ctx = Context::new(config.clone(), ContextOptions::default());
    let log = anodizer_core::log::StageLogger::new("test", anodizer_core::log::Verbosity::Quiet);
    setup_env(&mut ctx, &config, &log).expect("setup_env should succeed");
    assert_eq!(
        ctx.template_vars()
            .all_config_env()
            .get("DEFAULTS_ENV_OVERRIDE")
            .map(|s| s.as_str()),
        Some("b"),
        "top-level config.env should override defaults.env on duplicate key",
    );
}

/// Strict variable rendering — a template typo (`{{ .Tagg }}` instead
/// of `{{ .Tag }}`) used to silently pass the literal string through
/// to downstream publishers; the strict path makes it a hard error so
/// the user sees the failure at config-load.
#[test]
fn test_setup_env_variables_template_error_fails_load() {
    use std::collections::BTreeMap;
    let mut vars = BTreeMap::new();
    vars.insert(
        "bad".to_string(),
        "{{ NoSuchVariable | nonexistent_filter }}".to_string(),
    );
    let config = Config {
        variables: Some(vars),
        ..Default::default()
    };
    let mut ctx = Context::new(config.clone(), ContextOptions::default());
    let log = anodizer_core::log::StageLogger::new("test", anodizer_core::log::Verbosity::Quiet);
    let err = setup_env(&mut ctx, &config, &log)
        .expect_err("invalid variable template must fail the load");
    let msg = format!("{:#}", err);
    assert!(
        msg.contains("variables.bad"),
        "error should name the offending variable key, got: {msg}"
    );
}

/// When `ANODIZER_CURRENT_TAG` and `GORELEASER_CURRENT_TAG` are absent and
/// `GITHUB_REF_TYPE=tag`, the override must resolve to `GITHUB_REF_NAME`.
/// This guards the Release.yml path where GHA sets only the standard
/// `GITHUB_REF_*` vars and neither anodizer-specific var is exported.
#[test]
fn resolve_git_context_github_ref_name_fallback_fires_when_anodizer_tags_unset() {
    let config = Config {
        project_name: "test".to_string(),
        ..Default::default()
    };
    let ctx = ctx_with_env(
        &config,
        &[("GITHUB_REF_TYPE", "tag"), ("GITHUB_REF_NAME", "v1.2.3")],
    );
    let tag_override = resolve_tag_override(
        ctx.env_var("ANODIZER_CURRENT_TAG"),
        ctx.env_var("GORELEASER_CURRENT_TAG"),
        ctx.env_var("GITHUB_REF_TYPE"),
        ctx.env_var("GITHUB_REF_NAME"),
    );
    assert_eq!(
        tag_override.as_deref(),
        Some("v1.2.3"),
        "GITHUB_REF_NAME fallback must fire when both tag vars are absent"
    );
}

/// When `GITHUB_REF_TYPE` is not `tag` (e.g. `branch`), the
/// `GITHUB_REF_NAME` fallback must NOT fire — branch names are not tags.
#[test]
fn resolve_git_context_github_ref_name_fallback_skipped_for_branch_push() {
    let config = Config {
        project_name: "test".to_string(),
        ..Default::default()
    };
    let ctx = ctx_with_env(
        &config,
        &[("GITHUB_REF_TYPE", "branch"), ("GITHUB_REF_NAME", "master")],
    );
    let tag_override = resolve_tag_override(
        ctx.env_var("ANODIZER_CURRENT_TAG"),
        ctx.env_var("GORELEASER_CURRENT_TAG"),
        ctx.env_var("GITHUB_REF_TYPE"),
        ctx.env_var("GITHUB_REF_NAME"),
    );
    assert!(
        tag_override.is_none(),
        "GITHUB_REF_NAME must not be used as tag override when GITHUB_REF_TYPE=branch"
    );
}

/// Deterministic order — a value referencing an earlier-sorting key
/// resolves correctly because the BTreeMap iterates in alphabetical
/// order. (`b` references `a`; `a` sorts first, so `b` sees `a`.)
#[test]
fn test_setup_env_variables_resolve_in_sorted_order() {
    use std::collections::BTreeMap;
    let mut vars = BTreeMap::new();
    // Insert in reverse order to confirm BTreeMap iteration order
    // (not insertion order) drives resolution.
    vars.insert("b".to_string(), "{{ Var.a }}_v2".to_string());
    vars.insert("a".to_string(), "hello".to_string());
    let config = Config {
        project_name: "p".to_string(),
        variables: Some(vars),
        ..Default::default()
    };
    let mut ctx = Context::new(config.clone(), ContextOptions::default());
    let log = anodizer_core::log::StageLogger::new("test", anodizer_core::log::Verbosity::Quiet);
    setup_env(&mut ctx, &config, &log).expect("setup_env should succeed");
    // `b` references `a` and `a` sorts first, so the resolved value
    // for `b` is `hello_v2`.
    let rendered = ctx.render_template("{{ Var.b }}").expect("render Var.b");
    assert_eq!(rendered, "hello_v2");
}

/// A forward reference (a value referencing a sibling key that sorts LATER)
/// renders against an unset `.Var.<name>`. When the operator guards it with
/// `| default(value="")` it silently yields empty — `setup_env` must warn so
/// the blank substitution isn't a surprise.
#[test]
fn test_setup_env_variables_forward_reference_warns() {
    use std::collections::BTreeMap;
    let mut vars = BTreeMap::new();
    // `a` references `z`, which sorts AFTER `a`, so `z` is still unset when
    // `a` renders. The `default` filter swallows the missing-key error.
    vars.insert(
        "a".to_string(),
        "{{ Var.z | default(value=\"\") }}".to_string(),
    );
    vars.insert("z".to_string(), "later".to_string());
    let config = Config {
        project_name: "p".to_string(),
        variables: Some(vars),
        ..Default::default()
    };
    let mut ctx = Context::new(config.clone(), ContextOptions::default());
    let (log, capture) =
        anodizer_core::log::StageLogger::with_capture("test", anodizer_core::log::Verbosity::Quiet);
    setup_env(&mut ctx, &config, &log).expect("setup_env should succeed");
    let warnings = capture.warn_messages();
    assert!(
        warnings
            .iter()
            .any(|m| m.contains("variables.a") && m.contains('z') && m.contains("defined later")),
        "forward reference must emit a warning naming the key and its later \
             dependency; got: {warnings:?}"
    );
}

/// The forward-ref scan must not warn on a backward reference (the common,
/// correct case): `b` references `a`, `a` sorts first, so it is already set.
#[test]
fn test_setup_env_variables_backward_reference_no_warn() {
    use std::collections::BTreeMap;
    let mut vars = BTreeMap::new();
    vars.insert("b".to_string(), "{{ Var.a }}".to_string());
    vars.insert("a".to_string(), "hello".to_string());
    let config = Config {
        project_name: "p".to_string(),
        variables: Some(vars),
        ..Default::default()
    };
    let mut ctx = Context::new(config.clone(), ContextOptions::default());
    let (log, capture) =
        anodizer_core::log::StageLogger::with_capture("test", anodizer_core::log::Verbosity::Quiet);
    setup_env(&mut ctx, &config, &log).expect("setup_env should succeed");
    assert_eq!(
        capture.warn_count(),
        0,
        "a backward reference (dependency sorts first) must not warn"
    );
}

#[test]
fn parse_csv_list_none_passes_through() {
    assert_eq!(parse_csv_list(None, "--targets=<a,b>").unwrap(), None);
}

#[test]
fn parse_csv_list_splits_and_trims() {
    let got = parse_csv_list(Some(" a , b ,c"), "--targets=<a,b>")
        .unwrap()
        .unwrap();
    assert_eq!(got, vec!["a".to_string(), "b".to_string(), "c".to_string()]);
}

#[test]
fn parse_csv_list_drops_empty_tokens_from_double_and_trailing_commas() {
    let got = parse_csv_list(Some("a,,b,"), "--stages=<x,y>")
        .unwrap()
        .unwrap();
    assert_eq!(got, vec!["a".to_string(), "b".to_string()]);
}

#[test]
fn parse_csv_list_all_empty_is_error_with_flag_help() {
    let err = parse_csv_list(Some("  , , "), "--targets=<a,b>").unwrap_err();
    assert!(
        err.starts_with("--targets=<a,b> must list at least one entry"),
        "error must lead with the call-site flag help, got: {err}"
    );
}

#[test]
fn parse_csv_list_empty_string_is_error() {
    assert!(parse_csv_list(Some(""), "--flag=<x>").is_err());
}

#[test]
fn detect_duplicate_paths_unique_is_ok() {
    let a = Path::new("dist/a.tar.gz");
    let b = Path::new("dist/b.tar.gz");
    assert!(detect_duplicate_paths([a, b]).is_ok());
}

#[test]
fn detect_duplicate_paths_flags_repeat_with_count() {
    let a = Path::new("dist/a.tar.gz");
    let err = detect_duplicate_paths([a, a, a]).unwrap_err().to_string();
    assert!(
        err.contains("dist/a.tar.gz (3×)"),
        "must name the duplicated path with its occurrence count, got: {err}"
    );
}

#[test]
fn detect_duplicate_paths_empty_iter_is_ok() {
    let none: [&Path; 0] = [];
    assert!(detect_duplicate_paths(none).is_ok());
}

#[test]
fn detect_missing_files_present_relative_under_dist_is_ok() {
    let dist = tempfile::tempdir().unwrap();
    std::fs::write(dist.path().join("a.bin"), b"x").unwrap();
    let rel = Path::new("a.bin");
    assert!(detect_missing_files([rel], dist.path()).is_ok());
}

#[test]
fn detect_missing_files_absent_bails_naming_dist_root() {
    let dist = tempfile::tempdir().unwrap();
    let rel = Path::new("ghost.bin");
    let err = detect_missing_files([rel], dist.path())
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("ghost.bin"),
        "missing file must be named in the diagnostic, got: {err}"
    );
    assert!(
        err.contains(&dist.path().display().to_string()),
        "diagnostic must name the dist root it searched, got: {err}"
    );
}

#[test]
fn detect_missing_files_absolute_path_checked_literally() {
    let dist = tempfile::tempdir().unwrap();
    let abs = dist.path().join("nope.bin");
    let err = detect_missing_files([abs.as_path()], dist.path())
        .unwrap_err()
        .to_string();
    assert!(err.contains("nope.bin"));
}

#[test]
fn referenced_var_keys_lifts_each_var_dot_identifier() {
    let keys = referenced_var_keys("{{ .Var.FOO }}-{{ .Var.bar_baz }}");
    assert_eq!(keys, vec!["FOO", "bar_baz"]);
}

#[test]
fn referenced_var_keys_stops_at_non_identifier_char() {
    // The identifier ends at the dot / brace.
    let keys = referenced_var_keys("Var.alpha.Var.beta}");
    assert_eq!(keys, vec!["alpha", "beta"]);
}

#[test]
fn referenced_var_keys_empty_when_no_var_prefix() {
    assert!(referenced_var_keys("{{ .Version }} no vars here").is_empty());
}

#[test]
fn referenced_var_keys_bare_var_dot_with_no_identifier_yields_nothing() {
    // `Var.` immediately followed by a non-ident char contributes no key.
    assert!(referenced_var_keys("Var. ").is_empty());
}

#[test]
fn yaml_key_sort_key_strings_compare_on_raw_value() {
    let v = serde_yaml_ng::Value::String("zeta".to_string());
    assert_eq!(yaml_key_sort_key(&v), "zeta");
}

#[test]
fn yaml_key_sort_key_non_string_falls_back_to_debug() {
    let v = serde_yaml_ng::Value::Number(7.into());
    // A non-string key must still produce a deterministic, non-empty key.
    assert_eq!(yaml_key_sort_key(&v), format!("{:?}", v));
}

#[test]
fn resolve_force_token_config_field_wins_over_env() {
    let config = Config {
        force_token: Some(ForceTokenKind::Gitea),
        ..Default::default()
    };
    let env = anodizer_core::MapEnvSource::new().with("ANODIZER_FORCE_TOKEN", "gitlab");
    assert_eq!(
        resolve_force_token_with_env(&config, &env),
        Some(ForceTokenKind::Gitea)
    );
}

#[test]
fn resolve_force_token_reads_anodizer_env_case_insensitively() {
    let config = Config::default();
    let env = anodizer_core::MapEnvSource::new().with("ANODIZER_FORCE_TOKEN", "GitLab");
    assert_eq!(
        resolve_force_token_with_env(&config, &env),
        Some(ForceTokenKind::GitLab)
    );
}

#[test]
fn resolve_force_token_compat_alias_is_fallback() {
    let config = Config::default();
    let env = anodizer_core::MapEnvSource::new().with("GORELEASER_FORCE_TOKEN", "github");
    assert_eq!(
        resolve_force_token_with_env(&config, &env),
        Some(ForceTokenKind::GitHub)
    );
}

#[test]
fn resolve_force_token_anodizer_var_takes_precedence_over_compat_alias() {
    let config = Config::default();
    let env = anodizer_core::MapEnvSource::new()
        .with("ANODIZER_FORCE_TOKEN", "gitea")
        .with("GORELEASER_FORCE_TOKEN", "gitlab");
    assert_eq!(
        resolve_force_token_with_env(&config, &env),
        Some(ForceTokenKind::Gitea)
    );
}

#[test]
fn resolve_force_token_blank_anodizer_var_falls_back_to_the_compat_alias() {
    let config = Config::default();
    let env = anodizer_core::MapEnvSource::new()
        .with("ANODIZER_FORCE_TOKEN", "  ")
        .with("GORELEASER_FORCE_TOKEN", " gitlab\n");
    assert_eq!(
        resolve_force_token_with_env(&config, &env),
        Some(ForceTokenKind::GitLab)
    );
}

#[test]
fn resolve_force_token_unrecognized_backend_is_none() {
    let config = Config::default();
    let env = anodizer_core::MapEnvSource::new().with("ANODIZER_FORCE_TOKEN", "bitbucket");
    assert_eq!(resolve_force_token_with_env(&config, &env), None);
}

#[test]
fn resolve_force_token_unset_everywhere_is_none() {
    let config = Config::default();
    let env = anodizer_core::MapEnvSource::new();
    assert_eq!(resolve_force_token_with_env(&config, &env), None);
}

fn quiet_log() -> StageLogger {
    StageLogger::new("test", anodizer_core::log::Verbosity::Quiet)
}

/// A `!Tag`-tagged YAML mapping must still have its inner keys sorted —
/// the `Value::Tagged` arm recurses into the wrapped value. Without that
/// arm a tagged sub-map would emit in source order and drift the
/// determinism fingerprint.
#[test]
fn sort_yaml_mapping_sorts_inside_tagged_node() {
    use serde_yaml_ng::value::{Tag, TaggedValue};
    use serde_yaml_ng::{Mapping, Value};
    let mut inner = Mapping::new();
    inner.insert(Value::from("z"), Value::from(1));
    inner.insert(Value::from("a"), Value::from(2));
    let mut value = Value::Tagged(Box::new(TaggedValue {
        tag: Tag::new("Custom"),
        value: Value::Mapping(inner),
    }));
    sort_yaml_mapping(&mut value);
    let out = serde_yaml_ng::to_string(&value).unwrap();
    let a_pos = out.find("a:").expect("a: present");
    let z_pos = out.find("z:").expect("z: present");
    assert!(
        a_pos < z_pos,
        "keys inside a tagged node must be sorted; got {out:?}"
    );
}

/// A crate carrying a `release:` block, no token, and a non-snapshot /
/// non-dry-run / non-publish-only run must bail with the GitHub-specific
/// hint (the default token_type). Gated + serial: `setup_env` may mutate
/// process env through the default token-file loader.
#[cfg(unix)]
#[test]
#[serial_test::serial(setup_env)]
fn setup_env_missing_token_bails_with_github_hint() {
    let config = Config {
        project_name: "p".to_string(),
        crates: vec![CrateConfig {
            name: "p".to_string(),
            release: Some(anodizer_core::config::ReleaseConfig::default()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut ctx = ctx_with_env(&config, &[]);
    let err = setup_env(&mut ctx, &config, &quiet_log())
        .expect_err("a release-configured run with no token must bail");
    assert!(
        err.to_string().contains("no GitHub token found"),
        "unexpected error: {err}"
    );
}

/// `--crate a`, where only an unselected `b` has a `release:` block, makes
/// no GitHub release, so it asks for no token; selecting `b` does.
#[cfg(unix)]
#[test]
#[serial_test::serial(setup_env)]
fn setup_env_asks_for_a_token_only_for_a_selected_crates_release() {
    let crate_cfg = |name: &str, release: bool| CrateConfig {
        name: name.to_string(),
        release: release.then(anodizer_core::config::ReleaseConfig::default),
        ..Default::default()
    };
    let config = Config {
        project_name: "p".to_string(),
        crates: vec![crate_cfg("a", false), crate_cfg("b", true)],
        ..Default::default()
    };
    let mut ctx = ctx_with_env(&config, &[]);
    ctx.options.selected_crates = vec!["a".to_string()];
    setup_env(&mut ctx, &config, &quiet_log()).expect("--crate a needs no token");
    let mut ctx = ctx_with_env(&config, &[]);
    ctx.options.selected_crates = vec!["b".to_string()];
    let err = setup_env(&mut ctx, &config, &quiet_log()).expect_err("--crate b needs one");
    assert!(err.to_string().contains("no GitHub token found"), "{err}");
}

/// Snapshot mode must short-circuit the missing-token gate — a tokenless
/// snapshot is a supported local-validation flow.
#[cfg(unix)]
#[test]
#[serial_test::serial(setup_env)]
fn setup_env_missing_token_ok_in_snapshot() {
    let config = Config {
        project_name: "p".to_string(),
        crates: vec![CrateConfig {
            name: "p".to_string(),
            release: Some(anodizer_core::config::ReleaseConfig::default()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let opts = ContextOptions {
        snapshot: true,
        ..Default::default()
    };
    let mut ctx = Context::new(config.clone(), opts);
    ctx.set_env_source(anodizer_core::env_source::MapEnvSource::new());
    setup_env(&mut ctx, &config, &quiet_log())
        .expect("snapshot mode must skip the missing-token gate");
}

/// Two SCM tokens set without `force_token` is ambiguous — setup_env must
/// bail naming both offenders so the operator knows to set force_token.
/// Gated + serial: drives setup_env's process-env touchpoints.
#[cfg(unix)]
#[test]
#[serial_test::serial(setup_env)]
fn setup_env_multiple_tokens_without_force_bails() {
    let config = Config {
        project_name: "p".to_string(),
        ..Default::default()
    };
    let mut ctx = ctx_with_env(&config, &[("GITHUB_TOKEN", "gh"), ("GITLAB_TOKEN", "gl")]);
    let err = setup_env(&mut ctx, &config, &quiet_log())
        .expect_err("two tokens without force_token must bail");
    let msg = err.to_string();
    assert!(
        msg.contains("multiple SCM tokens set simultaneously")
            && msg.contains("GITHUB_TOKEN")
            && msg.contains("GITLAB_TOKEN"),
        "unexpected error: {msg}"
    );
}

/// A dry-run shows what a release would do; it must not leave real output
/// in `dist/`. metadata.json and artifacts.json are files no stage produced,
/// so a dry-run that wrote them would make the next real run refuse to build
/// over a populated dist.
#[test]
fn write_metadata_and_artifacts_leaves_dist_empty_in_dry_run() {
    let tmp = tempfile::tempdir().unwrap();
    let config = Config {
        project_name: "demo".to_string(),
        dist: tmp.path().to_path_buf(),
        ..Default::default()
    };
    let mut ctx = Context::new(
        config.clone(),
        ContextOptions {
            dry_run: true,
            ..Default::default()
        },
    );
    let (log, capture) = StageLogger::with_capture("test", anodizer_core::log::Verbosity::Quiet);
    write_metadata_and_artifacts(&mut ctx, &config, &log)
        .expect("a dry-run metadata write must succeed");

    let messages: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
    for name in ["metadata.json", "artifacts.json"] {
        let expected = format!("(dry-run) would write {}", tmp.path().join(name).display());
        assert!(
            messages.iter().any(|m| m == &expected),
            "a dry-run must report the write it skipped: {expected}; got {messages:?}"
        );
    }
    assert!(
        !tmp.path().join("metadata.json").exists(),
        "a dry-run must not write metadata.json"
    );
    assert!(
        !tmp.path().join("artifacts.json").exists(),
        "a dry-run must not write artifacts.json"
    );
}

/// `metadata.mod_timestamp` (when it renders non-empty) must be parsed and
/// stamped onto both metadata.json and artifacts.json. Assert the files
/// are written and the mtime matches the parsed epoch — proving the stamp arm
/// (not just the write) ran.
#[test]
fn write_metadata_and_artifacts_applies_mod_timestamp() {
    let tmp = tempfile::tempdir().unwrap();
    let config = Config {
        project_name: "demo".to_string(),
        dist: tmp.path().to_path_buf(),
        metadata: Some(anodizer_core::config::MetadataConfig {
            mod_timestamp: Some("1700000000".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut ctx = Context::new(config.clone(), ContextOptions::default());
    write_metadata_and_artifacts(&mut ctx, &config, &quiet_log())
        .expect("metadata + artifacts write must succeed");

    let meta = tmp.path().join("metadata.json");
    let arts = tmp.path().join("artifacts.json");
    assert!(meta.is_file(), "metadata.json must be written");
    assert!(arts.is_file(), "artifacts.json must be written");
    let mtime = std::fs::metadata(&meta)
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    assert_eq!(
        mtime, 1700000000,
        "metadata.json mtime must equal the rendered mod_timestamp epoch"
    );
}

/// A `metadata.mod_timestamp` no file time can hold is an error that names
/// the value.
#[test]
fn write_metadata_and_artifacts_refuses_a_mod_timestamp_out_of_range() {
    for raw in ["18446744073709551615", "1969-12-31T23:59:59Z"] {
        let tmp = tempfile::tempdir().unwrap();
        let config = Config {
            project_name: "demo".to_string(),
            dist: tmp.path().to_path_buf(),
            metadata: Some(anodizer_core::config::MetadataConfig {
                mod_timestamp: Some(raw.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut ctx = Context::new(config.clone(), ContextOptions::default());
        let err = write_metadata_and_artifacts(&mut ctx, &config, &quiet_log()).unwrap_err();
        assert!(format!("{err:#}").contains(&format!("'{raw}'")), "{err:#}");
    }
}

/// metadata.json must register as a Metadata artifact so downstream stages
/// can pick it up; artifacts.json must NOT self-register.
#[test]
fn write_metadata_and_artifacts_registers_metadata_artifact() {
    let tmp = tempfile::tempdir().unwrap();
    let config = Config {
        project_name: "demo".to_string(),
        dist: tmp.path().to_path_buf(),
        ..Default::default()
    };
    let mut ctx = Context::new(config.clone(), ContextOptions::default());
    write_metadata_and_artifacts(&mut ctx, &config, &quiet_log()).expect("write");
    let kinds: Vec<_> = ctx
        .artifacts
        .all()
        .iter()
        .filter(|a| a.name == "metadata.json")
        .map(|a| a.kind)
        .collect();
    assert_eq!(
        kinds,
        vec![ArtifactKind::Metadata],
        "exactly one metadata.json artifact of kind Metadata must be registered"
    );
}

/// metadata.json must carry the `ReleaseURL` the release stage resolved
/// into the template var (authoritative `html_url` or its derived
/// default). The action-side `release-url` output reads `.release_url`
/// from this file; announce/webhook templates render the same var, so
/// the two outputs must agree byte-for-byte. Single-crate shape: one
/// crate, root dist.
#[test]
fn write_metadata_json_emits_release_url_from_context() {
    let tmp = tempfile::tempdir().unwrap();
    let config = Config {
        project_name: "demo".to_string(),
        dist: tmp.path().to_path_buf(),
        ..Default::default()
    };
    let mut ctx = Context::new(config.clone(), ContextOptions::default());
    ctx.template_vars_mut().set("Tag", "v1.2.3");
    ctx.set_release_url("https://github.com/acme/demo/releases/tag/v1.2.3");

    let path = write_metadata_json(&ctx, &config, &quiet_log()).expect("metadata write");
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        json["release_url"], "https://github.com/acme/demo/releases/tag/v1.2.3",
        "release_url must mirror the ReleaseURL template var"
    );
    assert_eq!(json["tag"], "v1.2.3");
}

/// When no release URL is derivable (snapshot with the release stage
/// skipped, `--skip=release`, no SCM repo configured) `ReleaseURL`
/// stays unset and `release_url` must emit as an empty string — the
/// same absent-value shape as the sibling `tag` / `previous_tag` /
/// `commit` keys, and `jq '.release_url // empty'` on the consumer
/// side still yields empty output.
#[test]
fn write_metadata_json_release_url_empty_when_unset() {
    let tmp = tempfile::tempdir().unwrap();
    let config = Config {
        project_name: "demo".to_string(),
        dist: tmp.path().to_path_buf(),
        ..Default::default()
    };
    let ctx = Context::new(config.clone(), ContextOptions::default());
    assert!(
        ctx.template_vars().get("ReleaseURL").is_none(),
        "precondition: ReleaseURL starts unset"
    );

    let path = write_metadata_json(&ctx, &config, &quiet_log()).expect("metadata write");
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        json["release_url"], "",
        "unset ReleaseURL must emit an empty release_url, matching the \
             empty-string style of the sibling keys"
    );
}

/// Workspace-lockstep shape: multiple crates, one shared version/tag,
/// ONE metadata.json at the workspace-root dist. The root file must
/// carry the release URL the pipeline resolved for the shared tag.
#[test]
fn write_metadata_json_lockstep_root_carries_shared_release_url() {
    let tmp = tempfile::tempdir().unwrap();
    let root_dist = tmp.path().join("dist");
    let config = Config {
        project_name: "cfgd".to_string(),
        dist: root_dist.clone(),
        crates: vec![
            anodizer_core::config::CrateConfig {
                name: "cfgd".to_string(),
                tag_template: Some("v{{ Version }}".to_string()),
                ..Default::default()
            },
            anodizer_core::config::CrateConfig {
                name: "cfgd-core".to_string(),
                tag_template: Some("v{{ Version }}".to_string()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let mut ctx = Context::new(config.clone(), ContextOptions::default());
    ctx.template_vars_mut().set("Version", "0.4.0");
    ctx.template_vars_mut().set("Tag", "v0.4.0");
    ctx.set_release_url("https://github.com/acme/cfgd/releases/tag/v0.4.0");

    let path = write_metadata_json(&ctx, &config, &quiet_log()).expect("metadata write");
    assert_eq!(
        path,
        root_dist.join("metadata.json"),
        "lockstep writes a single metadata.json at the workspace-root dist"
    );
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(
        json["release_url"], "https://github.com/acme/cfgd/releases/tag/v0.4.0",
        "root metadata must carry the shared-tag release URL"
    );
    assert_eq!(json["tag"], "v0.4.0");
}

/// A preserved manifest names its files `./dist/<file>`; the manifest a
/// publish-only run writes back names them under the dist it read,
/// `./dist/<crate>/<file>`. Both resolve to that dist, so a second run over a
/// per-crate dist finds its files.
#[test]
fn a_manifest_path_already_under_the_dist_keeps_its_place() {
    let tmp = tempfile::tempdir().unwrap();
    let manifest = tmp.path().join("artifacts.json");
    std::fs::write(
        &manifest,
        r#"[
          {"kind":"archive","name":"p.tar.gz","path":"./dist/p.tar.gz","target":"x86_64-unknown-linux-gnu","crate_name":"a","metadata":{},"size":null},
          {"kind":"archive","name":"q.tar.gz","path":"./dist/a/q.tar.gz","target":"x86_64-unknown-linux-gnu","crate_name":"a","metadata":{},"size":null},
          {"kind":"archive","name":"r.tar.gz","path":"dist/a/r.tar.gz","target":"x86_64-unknown-linux-gnu","crate_name":"a","metadata":{},"size":null},
          {"kind":"binary","name":"bin","path":".det-tmp/target/bin","target":"x86_64-unknown-linux-gnu","crate_name":"a","metadata":{},"size":null}
        ]"#,
    )
    .unwrap();
    for dist in [PathBuf::from("./dist/a"), PathBuf::from("dist/a")] {
        let mut ctx = Context::new(Config::default(), ContextOptions::default());
        load_artifacts_from_manifest(&mut ctx, &dist, &manifest).expect("load manifest");
        let paths: Vec<PathBuf> = ctx.artifacts.all().iter().map(|a| a.path.clone()).collect();
        assert_eq!(
            paths,
            [
                dist.join("p.tar.gz"),
                dist.join("q.tar.gz"),
                dist.join("r.tar.gz"),
                PathBuf::from(".det-tmp/target/bin"),
            ],
            "dist {}",
            dist.display()
        );
    }
}

/// Two manifest entries sharing the same path with `target: null` (e.g. a
/// source archive duplicated across shard manifests) must collapse to a
/// single registry entry — the second is skipped.
#[test]
fn load_manifest_dedupes_targetless_duplicate_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let dist = tmp.path();
    let manifest = dist.join("artifacts.json");
    std::fs::write(
            &manifest,
            r#"[
              {"kind":"archive","name":"src.tar.gz","path":"dist/src.tar.gz","target":null,"crate_name":"demo","metadata":{},"size":null},
              {"kind":"archive","name":"src.tar.gz","path":"dist/src.tar.gz","target":null,"crate_name":"demo","metadata":{},"size":null}
            ]"#,
        )
        .unwrap();
    let config = Config {
        dist: dist.to_path_buf(),
        ..Default::default()
    };
    let mut ctx = Context::new(config, ContextOptions::default());
    load_artifacts_from_manifest(&mut ctx, dist, &manifest).expect("load manifest");
    let count = ctx
        .artifacts
        .all()
        .iter()
        .filter(|a| a.path == dist.join("src.tar.gz"))
        .count();
    assert_eq!(
        count, 1,
        "a targetless artifact duplicated across shard manifests must register once"
    );
}

//
// Exercises the exact runtime sequence `publish_only::run_one_crate_dist`
// performs — REAL `load_artifacts_from_manifest` (rehydrate a preserved
// dist whose manifest already records the per-target Checksum sidecars
// with a recorded size) followed by a REAL `ChecksumStage.run` in split
// mode (which re-emits those same `<archive>.sha256` sidecars). The
// determinism harness never runs the publish-side stages, and the
// builders-level tests only assert stage ORDER, so this is the only place
// the rehydrate→re-checksum slice executes. A non-idempotent
// `ArtifactRegistry::add` re-appends each sidecar at its already-present
// (path, Checksum) coordinate, doubling it for every downstream publisher.

/// A re-checksum over a rehydrated registry that already holds the
/// per-target Checksum sidecars must leave exactly one artifact per
/// (path, kind) — the re-add at an existing coordinate is an idempotent
/// update that adds no second entry.
#[test]
fn rehydrate_then_checksum_split_has_no_duplicate_artifacts() {
    use anodizer_core::config::{ChecksumConfig, CrateConfig};
    use anodizer_core::stage::Stage;
    use anodizer_core::test_helpers::TestContextBuilder;
    use anodizer_stage_checksum::ChecksumStage;

    let tmp = tempfile::TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    std::fs::create_dir_all(&dist).unwrap();

    // A prior shard already produced the archive AND its split sidecar on
    // disk; the preserved dist carries both.
    let archive = dist.join("myapp-1.0.0-linux-amd64.tar.gz");
    std::fs::write(&archive, b"fake archive content").unwrap();
    let sidecar = dist.join("myapp-1.0.0-linux-amd64.tar.gz.sha256");
    std::fs::write(&sidecar, b"0".repeat(64)).unwrap();

    // The preserved manifest records the archive and its Checksum sidecar
    // with a concrete `size`, exactly as a post-pipeline `artifacts.json`
    // would after a split-mode shard run.
    let manifest = dist.join("artifacts.json");
    std::fs::write(
            &manifest,
            r#"[
              {"kind":"archive","name":"myapp-1.0.0-linux-amd64.tar.gz","path":"dist/myapp-1.0.0-linux-amd64.tar.gz","target":"x86_64-unknown-linux-gnu","crate_name":"myapp","metadata":{},"size":20},
              {"kind":"checksum","name":"myapp-1.0.0-linux-amd64.tar.gz.sha256","path":"dist/myapp-1.0.0-linux-amd64.tar.gz.sha256","target":"x86_64-unknown-linux-gnu","crate_name":"myapp","metadata":{"algorithm":"sha256"},"size":64}
            ]"#,
        )
        .unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            checksum: Some(ChecksumConfig {
                split: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        }])
        .build();

    // Rehydrate via the same loader publish-only uses.
    load_artifacts_from_manifest(&mut ctx, &dist, &manifest).expect("rehydrate manifest");
    let rehydrated = ctx.artifacts.all().len();
    assert_eq!(rehydrated, 2, "manifest seeds the archive + its sidecar");

    // Re-run the checksum stage over the rehydrated registry — split mode
    // re-emits the same `<archive>.sha256` sidecar.
    ChecksumStage.run(&mut ctx).expect("checksum stage");

    // No (path, kind) pair may appear twice.
    let mut seen: std::collections::HashSet<(PathBuf, ArtifactKind)> =
        std::collections::HashSet::new();
    for a in ctx.artifacts.all() {
        assert!(
            seen.insert((a.path.clone(), a.kind)),
            "duplicate (path, kind) after re-checksum: {} / {:?}",
            a.path.display(),
            a.kind
        );
    }

    // Re-checksum is idempotent: the registry holds exactly the rehydrated
    // unique set.
    assert_eq!(
        ctx.artifacts.all().len(),
        rehydrated,
        "split re-checksum over a rehydrated dist must not add a duplicate sidecar"
    );
}

//
// The emit-mode in-toto statement registers as `UploadableFile`, a kind
// `ArtifactRegistry::add` deliberately does NOT collapse (a same-path
// UploadableFile collision is a real emission bug for genuine user assets).
// A preserved dist produced by an emit-mode harness run carries that
// statement in its manifest, so a publish-only re-run rehydrates it and
// then AttestStage re-emits it byte-for-byte at the same path. Without an
// already-present guard the re-add duplicates `(path, UploadableFile)`,
// and every downstream publisher re-processes the doubled asset.

/// AttestStage emit mode re-run over a rehydrated dist that already holds
/// the in-toto statement must leave exactly one artifact per (path, kind)
/// — the re-emit at an existing UploadableFile coordinate is a skip, never
/// a second entry.
#[test]
fn rehydrate_then_attest_emit_has_no_duplicate_artifacts() {
    use anodizer_core::config::{AttestationConfig, AttestationMode, CrateConfig};
    use anodizer_core::stage::Stage;
    use anodizer_core::test_helpers::TestContextBuilder;
    use anodizer_stage_attest::AttestStage;

    let tmp = tempfile::TempDir::new().unwrap();
    let dist = tmp.path().join("dist");
    std::fs::create_dir_all(&dist).unwrap();

    // A prior emit-mode shard produced the archive AND the in-toto
    // statement on disk; the preserved dist carries both.
    let archive = dist.join("myapp-1.0.0-linux-amd64.tar.gz");
    std::fs::write(&archive, b"fake archive content").unwrap();
    let statement = dist.join(AttestationConfig::STATEMENT_NAME);
    std::fs::write(
        &statement,
        b"{\"_type\":\"https://in-toto.io/Statement/v1\"}\n",
    )
    .unwrap();

    // The preserved manifest records the archive (with its sha256, the
    // subject digest attestation reuses) and the emit statement as an
    // UploadableFile, exactly as a post-pipeline `artifacts.json` would
    // after an emit-mode shard run.
    let manifest = dist.join("artifacts.json");
    std::fs::write(
            &manifest,
            r#"[
              {"kind":"archive","name":"myapp-1.0.0-linux-amd64.tar.gz","path":"dist/myapp-1.0.0-linux-amd64.tar.gz","target":"x86_64-unknown-linux-gnu","crate_name":"myapp","metadata":{"sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},"size":20},
              {"kind":"uploadable_file","name":"attestation.intoto.jsonl","path":"dist/attestation.intoto.jsonl","crate_name":"myapp","metadata":{"attestation_statement":"true"},"size":42}
            ]"#,
        )
        .unwrap();

    let mut ctx = TestContextBuilder::new()
        .project_name("myapp")
        .tag("v1.0.0")
        .dist(dist.clone())
        .crates(vec![CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            ..Default::default()
        }])
        .build();
    ctx.config.attestations = Some(AttestationConfig {
        enabled: true,
        mode: Some(AttestationMode::Emit),
        ..Default::default()
    });

    // Rehydrate via the same loader publish-only uses.
    load_artifacts_from_manifest(&mut ctx, &dist, &manifest).expect("rehydrate manifest");
    let rehydrated = ctx.artifacts.all().len();
    assert_eq!(rehydrated, 2, "manifest seeds the archive + its statement");

    // Re-run the attest stage over the rehydrated registry — emit mode
    // re-derives the same statement at the same path.
    AttestStage.run(&mut ctx).expect("attest stage");

    // No (path, kind) pair may appear twice across ALL kinds.
    let mut seen: std::collections::HashSet<(PathBuf, ArtifactKind)> =
        std::collections::HashSet::new();
    for a in ctx.artifacts.all() {
        assert!(
            seen.insert((a.path.clone(), a.kind)),
            "duplicate (path, kind) after re-emit: {} / {:?}",
            a.path.display(),
            a.kind
        );
    }

    // Re-emit is idempotent: the registry holds exactly the rehydrated
    // unique set.
    assert_eq!(
        ctx.artifacts.all().len(),
        rehydrated,
        "emit re-run over a rehydrated dist must not add a duplicate statement"
    );
}

//
// resolve_git_context shells to `git` in the process cwd. Driving its
// crate-selection + snapshot-default branches hermetically needs the cwd
// swapped to an empty git repo with no tags. Callers are serial(cwd): the
// cwd swap is process-global.

fn with_empty_git_repo_cwd(body: impl FnOnce()) {
    let tmp = tempfile::tempdir().unwrap();
    assert!(
        anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = std::process::Command::new("git");
                cmd.args(["init", "-q"]).current_dir(tmp.path());
                cmd
            },
            "git",
        )
        .status
        .success(),
        "git init must succeed",
    );
    // The shared CwdGuard swaps into `tmp` and restores the original cwd on
    // Drop — panic-safe, so a panicking `body` still restores. Declared
    // after `tmp` so the guard drops (restores cwd) before the tempdir is
    // deleted.
    let _cwd = anodizer_core::test_helpers::CwdGuard::new(tmp.path()).unwrap();
    body();
}

/// Like [`with_empty_git_repo_cwd`] but seeds a committed, tagged HEAD and
/// then leaves the tree DIRTY (an uncommitted change), so the dirty-tree
/// guard in `resolve_git_context` is exercised against a real tag. Hermetic
/// committer identity is supplied via env so the helper never depends on a
/// global `git config`.
#[cfg(unix)]
fn with_tagged_dirty_repo_cwd(tag: &str, body: impl FnOnce()) {
    with_dirty_repo_cwd(Some(tag), body)
}

/// One committed file, optionally tagged, then an unstaged edit on top.
fn with_dirty_repo_cwd(tag: Option<&str>, body: impl FnOnce()) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let git = |args: &[&str]| {
        let out = anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = std::process::Command::new("git");
                cmd.args(args)
                    .current_dir(dir)
                    .env("GIT_AUTHOR_NAME", "t")
                    .env("GIT_AUTHOR_EMAIL", "t@e")
                    .env("GIT_COMMITTER_NAME", "t")
                    .env("GIT_COMMITTER_EMAIL", "t@e");
                cmd
            },
            "git",
        );
        assert!(out.status.success(), "git {args:?} must succeed");
    };
    git(&["init", "-q"]);
    std::fs::write(dir.join("f.txt"), "v1\n").unwrap();
    git(&["add", "f.txt"]);
    git(&["commit", "-q", "-m", "init"]);
    if let Some(tag) = tag {
        git(&["tag", tag]);
    }
    // Leave the tree dirty: an unstaged edit on the committed file.
    std::fs::write(dir.join("f.txt"), "v2\n").unwrap();

    // Swap into the tagged-dirty repo; CwdGuard restores on Drop. `dir`
    // borrows `tmp`, declared first, so it outlives the guard's restore.
    let _cwd = anodizer_core::test_helpers::CwdGuard::new(dir).unwrap();
    body();
}

/// Like [`with_empty_git_repo_cwd`] but seeds two committed, tagged
/// commits — `older_tag` on the first commit, `head_tag` on HEAD — so a
/// latest-tag / previous-tag resolution has two same-family tags to
/// discover. Hermetic committer identity is supplied via env so the
/// helper never depends on a global `git config`.
#[cfg(unix)]
fn with_two_tagged_commits_repo_cwd(older_tag: &str, head_tag: &str, body: impl FnOnce()) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let git = |args: &[&str]| {
        let out = anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = std::process::Command::new("git");
                cmd.args(args)
                    .current_dir(dir)
                    .env("GIT_AUTHOR_NAME", "t")
                    .env("GIT_AUTHOR_EMAIL", "t@e")
                    .env("GIT_COMMITTER_NAME", "t")
                    .env("GIT_COMMITTER_EMAIL", "t@e");
                cmd
            },
            "git",
        );
        assert!(out.status.success(), "git {args:?} must succeed");
    };
    git(&["init", "-q"]);
    std::fs::write(dir.join("f.txt"), "v1\n").unwrap();
    git(&["add", "f.txt"]);
    git(&["commit", "-q", "-m", "init"]);
    git(&["tag", older_tag]);
    std::fs::write(dir.join("f.txt"), "v2\n").unwrap();
    git(&["add", "f.txt"]);
    git(&["commit", "-q", "-m", "second"]);
    git(&["tag", head_tag]);

    // The shared CwdGuard swaps into `tmp` and restores cwd on Drop
    // (panic-safe). Declared after `tmp` so it outlives the guard's
    // restore before the tempdir is deleted.
    let _cwd = anodizer_core::test_helpers::CwdGuard::new(dir).unwrap();
    body();
}

/// Build a context backed by an EMPTY env source so the tag-discovery env
/// chain (`ANODIZER_CURRENT_TAG`, `GITHUB_REF_TYPE`/`GITHUB_REF_NAME`, …)
/// resolves to nothing. anodizer's own CI runs under GitHub Actions, which
/// exports `GITHUB_REF_*`; without this isolation those would leak in as a
/// tag override and mask the no-tag branches under test.
fn empty_env_ctx(config: &Config, opts: ContextOptions) -> Context {
    let mut ctx = Context::new(config.clone(), opts);
    ctx.set_env_source(anodizer_core::env_source::MapEnvSource::new());
    ctx
}

/// A workspace-only config (no top-level crates) in snapshot mode must
/// resolve `first_crate` from the workspace fallback and, finding no tag,
/// default Version to 0.0.0 — proving both the workspace-crate selection
/// arm and the snapshot tag-default arm.
#[cfg(unix)]
#[test]
#[serial_test::serial(cwd)]
fn resolve_git_context_workspace_only_snapshot_defaults_version() {
    with_empty_git_repo_cwd(|| {
        let config = Config {
            project_name: "ws".to_string(),
            workspaces: Some(vec![WorkspaceConfig {
                name: "w".to_string(),
                crates: vec![CrateConfig {
                    name: "wcrate".to_string(),
                    path: ".".to_string(),
                    tag_template: Some("wcrate-v{{ .Version }}".to_string()),
                    ..Default::default()
                }],
                ..Default::default()
            }]),
            ..Default::default()
        };
        let opts = ContextOptions {
            snapshot: true,
            ..Default::default()
        };
        let mut ctx = empty_env_ctx(&config, opts);
        resolve_git_context(&mut ctx, &config, &quiet_log())
            .expect("snapshot workspace-only resolve must succeed");
        assert_eq!(
            ctx.template_vars().get("Version").map(String::as_str),
            Some("0.0.0"),
            "workspace-only snapshot must default Version to 0.0.0 via the v0.0.0 tag"
        );
    });
}

/// No crates and no workspaces: the repository is released in the `v`
/// family `anodizer tag` creates for it, so an untagged repository is held
/// to the same rule as a crate config (a tag, or `--snapshot`), a snapshot
/// stamps `0.0.0`, and a tagged HEAD sets `Tag` and `Version`.
#[cfg(unix)]
#[test]
#[serial_test::serial(cwd)]
fn resolve_git_context_without_crates_reads_the_repository_family() {
    let config = Config {
        project_name: "empty".to_string(),
        ..Default::default()
    };
    with_empty_git_repo_cwd(|| {
        let mut ctx = empty_env_ctx(&config, ContextOptions::default());
        let err = resolve_git_context(&mut ctx, &config, &quiet_log())
            .expect_err("an untagged repository needs a tag or --snapshot");
        assert!(err.to_string().contains("no git tag found"), "{err}");
        let opts = ContextOptions {
            snapshot: true,
            ..Default::default()
        };
        let mut ctx = empty_env_ctx(&config, opts);
        resolve_git_context(&mut ctx, &config, &quiet_log()).expect("snapshot resolves");
        assert_eq!(
            ctx.template_vars().get("Version").map(String::as_str),
            Some("0.0.0")
        );
    });
    with_two_tagged_commits_repo_cwd("v0.1.0", "v0.2.0", || {
        let mut ctx = empty_env_ctx(&config, ContextOptions::default());
        resolve_git_context(&mut ctx, &config, &quiet_log()).expect("tagged HEAD resolves");
        assert_eq!(
            ctx.template_vars().get("Tag").map(String::as_str),
            Some("v0.2.0")
        );
        assert_eq!(
            ctx.template_vars().get("Version").map(String::as_str),
            Some("0.2.0")
        );
    });
}

/// One config per mode, with the tag prefix of the family its first crate
/// releases in: no crates, a single crate, a lockstep workspace, and a
/// per-crate workspace whose first track (`crd-v`) has sibling families.
#[cfg(unix)]
fn config_modes() -> Vec<(&'static str, Config, &'static str)> {
    let krate = |name: &str, template: &str| CrateConfig {
        name: name.to_string(),
        path: ".".to_string(),
        tag_template: Some(template.to_string()),
        ..Default::default()
    };
    let config_of = |crates: Vec<CrateConfig>| Config {
        project_name: "p".to_string(),
        crates,
        ..Default::default()
    };
    vec![
        ("no crates", config_of(vec![]), "v"),
        (
            "single crate",
            config_of(vec![krate("x", "v{{ Version }}")]),
            "v",
        ),
        (
            "lockstep",
            config_of(vec![
                krate("core", "v{{ Version }}"),
                krate("cli", "v{{ Version }}"),
            ]),
            "v",
        ),
        ("per-crate", multi_family_config(), "crd-v"),
    ]
}

/// A dry run builds without a tag at HEAD: the family's tag on an earlier
/// commit is read with a warning, and a real run still stops on it.
#[cfg(unix)]
#[test]
#[serial_test::serial(cwd)]
fn resolve_git_context_dry_run_reads_a_tag_behind_head() {
    for (mode, config, prefix) in config_modes() {
        let tag = format!("{prefix}0.1.0");
        with_tagged_commits_repo_cwd(&[&[&tag], &[]], || {
            let opts = ContextOptions {
                dry_run: true,
                ..Default::default()
            };
            let mut ctx = empty_env_ctx(&config, opts);
            resolve_git_context(&mut ctx, &config, &quiet_log())
                .unwrap_or_else(|e| panic!("{mode}: a dry run goes on: {e:#}"));
            assert_eq!(
                ctx.template_vars().get("Tag").map(String::as_str),
                Some(tag.as_str()),
                "{mode}"
            );
            let mut ctx = empty_env_ctx(&config, ContextOptions::default());
            let err = resolve_git_context(&mut ctx, &config, &quiet_log())
                .expect_err("a real run stops on a tag behind HEAD");
            assert!(
                err.to_string().contains("does not point at HEAD"),
                "{mode}: {err}"
            );
        });
    }
}

/// A release of a checked-out older tag stamps that tag: HEAD carries
/// `<family>0.1.0` while the family's newest is `<family>0.2.0`, and the run
/// resolves `Tag` and `Version` from HEAD in every config mode (no crates, a
/// single crate, a lockstep workspace, and one track of a per-crate
/// workspace beside a newer sibling family).
#[cfg(unix)]
#[test]
#[serial_test::serial(cwd)]
fn resolve_git_context_reads_the_family_tag_at_head_not_the_newest() {
    for (mode, config, prefix) in config_modes() {
        let older = format!("{prefix}0.1.0");
        let newer = format!("{prefix}0.2.0");
        with_tagged_commits_repo_cwd(&[&[&older], &[&newer, "v9.0.0"]], || {
            let out = anodizer_core::test_helpers::output_with_spawn_retry(
                || {
                    let mut cmd = std::process::Command::new("git");
                    cmd.args(["checkout", "-q", &older]);
                    cmd
                },
                "git",
            );
            assert!(out.status.success(), "{mode}: checkout {older}");
            let mut ctx = empty_env_ctx(&config, ContextOptions::default());
            resolve_git_context(&mut ctx, &config, &quiet_log())
                .unwrap_or_else(|e| panic!("{mode}: a release at {older} resolves: {e:#}"));
            assert_eq!(
                ctx.template_vars().get("Tag").map(String::as_str),
                Some(older.as_str()),
                "{mode}"
            );
            assert_eq!(
                ctx.template_vars().get("Version").map(String::as_str),
                Some("0.1.0"),
                "{mode}"
            );
        });
    }
}

/// Non-snapshot, non-dry-run, no tags, with a selectable crate must be a
/// hard error: `resolve_git_context` bails demanding a tag or --snapshot.
#[cfg(unix)]
#[test]
#[serial_test::serial(cwd)]
fn resolve_git_context_no_tag_non_snapshot_bails() {
    with_empty_git_repo_cwd(|| {
        let config = Config {
            project_name: "x".to_string(),
            crates: vec![CrateConfig {
                name: "x".to_string(),
                path: ".".to_string(),
                tag_template: Some("x-v{{ .Version }}".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut ctx = empty_env_ctx(&config, ContextOptions::default());
        let err = resolve_git_context(&mut ctx, &config, &quiet_log())
            .expect_err("no tag + non-snapshot must bail");
        assert!(
            err.to_string().contains("no git tag found"),
            "unexpected error: {err}"
        );
    });
}

/// A crate with an UNSET `tag_template` in a `{name}-v`-convention
/// workspace: the latest-tag matcher and the previous-tag prefix filter
/// must resolve the SAME family. If the matcher instead falls back to
/// the built-in `v{{ Version }}` default (bucket A) it finds nothing
/// among the `widget-v*` tags and `resolve_git_context` bails demanding
/// a tag even though `widget-v0.2.0` sits right at HEAD.
#[cfg(unix)]
#[test]
#[serial_test::serial(cwd)]
fn resolve_git_context_unset_template_resolves_name_v_family_consistently() {
    with_two_tagged_commits_repo_cwd("widget-v0.1.0", "widget-v0.2.0", || {
        let config = Config {
            project_name: "widget".to_string(),
            crates: vec![CrateConfig {
                name: "widget".to_string(),
                path: ".".to_string(),
                tag_template: None,
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut ctx = empty_env_ctx(&config, ContextOptions::default());
        resolve_git_context(&mut ctx, &config, &quiet_log()).expect(
            "an UNSET tag_template must still resolve the {name}-v convention \
                 family at HEAD even when no bare-v tag exists",
        );
        assert_eq!(
            ctx.template_vars().get("Tag").map(String::as_str),
            Some("widget-v0.2.0"),
            "latest-tag matcher must find the {{name}}-v family tag at HEAD"
        );
        assert_eq!(
            ctx.git_info.as_ref().and_then(|gi| gi.previous_tag.clone()),
            Some("widget-v0.1.0".to_string()),
            "PreviousTag must resolve the SAME {{name}}-v family as the current tag"
        );
    });
}

/// The same no-tag, non-snapshot setup that bails above must NOT bail under
/// `notify: true`: a notification side-channel (e.g. an `on_error:` hook)
/// must render and send even with no tag, falling back to the v0.0.0
/// synthetic so `{{ Tag }}` still resolves.
#[cfg(unix)]
#[test]
#[serial_test::serial(cwd)]
fn resolve_git_context_notify_no_tag_defaults_v0() {
    with_empty_git_repo_cwd(|| {
        let config = Config {
            project_name: "x".to_string(),
            crates: vec![CrateConfig {
                name: "x".to_string(),
                path: ".".to_string(),
                tag_template: Some("x-v{{ .Version }}".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let opts = ContextOptions {
            notify: true,
            ..Default::default()
        };
        let mut ctx = empty_env_ctx(&config, opts);
        resolve_git_context(&mut ctx, &config, &quiet_log())
            .expect("notify must not bail on a missing tag");
        assert_eq!(
            ctx.template_vars().get("Version").map(String::as_str),
            Some("0.0.0"),
            "notify with no tag must default Version to 0.0.0"
        );
    });
}

/// A snapshot of an untagged repository still reads the tree's dirty
/// state: the synthetic tag does not make the tree clean.
#[test]
#[serial_test::serial(cwd)]
fn resolve_git_context_snapshot_of_an_untagged_repo_keeps_the_dirty_state() {
    with_dirty_repo_cwd(None, || {
        let config = Config {
            project_name: "x".to_string(),
            crates: vec![CrateConfig {
                name: "x".to_string(),
                path: ".".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let opts = ContextOptions {
            snapshot: true,
            ..Default::default()
        };
        let mut ctx = empty_env_ctx(&config, opts);
        resolve_git_context(&mut ctx, &config, &quiet_log())
            .expect("a snapshot resolves on an untagged dirty tree");
        let info = ctx.git_info.as_ref().expect("git info");
        assert!(
            info.dirty,
            "the dirty state is carried into the untagged run"
        );
        assert_eq!(
            ctx.template_vars().get("GitTreeState"),
            Some(&"dirty".to_string())
        );
    });
}

/// A dirty working tree on a tagged HEAD is the exact state an `on_error:`
/// notify hook runs in after a failed release (partial `dist/`, in-flight
/// writeback). Without `notify` it is a hard bail; with `notify: true` it
/// must resolve cleanly so the alert is never lost.
#[cfg(unix)]
#[test]
#[serial_test::serial(cwd)]
fn resolve_git_context_notify_dirty_tree_does_not_bail() {
    with_tagged_dirty_repo_cwd("x-v0.1.0", || {
        let config = Config {
            project_name: "x".to_string(),
            crates: vec![CrateConfig {
                name: "x".to_string(),
                path: ".".to_string(),
                tag_template: Some("x-v{{ .Version }}".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        };

        // Baseline: a dirty tree with default options is a hard bail.
        let mut bail_ctx = empty_env_ctx(&config, ContextOptions::default());
        let err = resolve_git_context(&mut bail_ctx, &config, &quiet_log())
            .expect_err("dirty tree + default options must bail");
        assert!(
            err.to_string().contains("dirty state"),
            "unexpected error: {err}"
        );

        // notify relaxes it: same dirty tree resolves cleanly.
        let opts = ContextOptions {
            notify: true,
            ..Default::default()
        };
        let mut ctx = empty_env_ctx(&config, opts);
        resolve_git_context(&mut ctx, &config, &quiet_log())
            .expect("notify must not bail on a dirty tree");
    });
}

/// In a git repo with no `origin` remote, `auto_detect_github` can't detect
/// a repo, so a crate with a release block but no `github:` is left as-is
/// (the warn arm fires, no github filled). Gated + serial: cwd swap.
#[cfg(unix)]
#[test]
#[serial_test::serial(cwd)]
fn auto_detect_github_leaves_github_none_without_remote() {
    with_empty_git_repo_cwd(|| {
        let mut config = Config {
            project_name: "x".to_string(),
            crates: vec![CrateConfig {
                name: "x".to_string(),
                release: Some(anodizer_core::config::ReleaseConfig::default()),
                ..Default::default()
            }],
            ..Default::default()
        };
        auto_detect_github(&mut config, &quiet_log(), false, std::path::Path::new(".")).unwrap();
        assert!(
            config.crates[0].release.as_ref().unwrap().github.is_none(),
            "with no detectable remote, the missing github block must stay None"
        );
    });
}

/// The auto-detected slug fills a WORKSPACE crate's missing `github`
/// block as well as top-level entries — a workspace-only crate's release
/// stage reads the same per-crate override.
#[cfg(unix)]
#[test]
#[serial_test::serial(cwd)]
fn auto_detect_github_fills_workspace_crates_from_remote() {
    with_empty_git_repo_cwd(|| {
        assert!(
            std::process::Command::new("git")
                .args([
                    "remote",
                    "add",
                    "origin",
                    "https://github.com/acme/widget.git"
                ])
                .status()
                .unwrap()
                .success(),
            "git remote add must succeed"
        );
        let mut config = Config {
            project_name: "x".to_string(),
            crates: vec![CrateConfig {
                name: "top".to_string(),
                release: Some(anodizer_core::config::ReleaseConfig::default()),
                ..Default::default()
            }],
            workspaces: Some(vec![WorkspaceConfig {
                name: "ws".to_string(),
                crates: vec![CrateConfig {
                    name: "member".to_string(),
                    release: Some(anodizer_core::config::ReleaseConfig::default()),
                    ..Default::default()
                }],
                ..Default::default()
            }]),
            ..Default::default()
        };
        auto_detect_github(&mut config, &quiet_log(), false, std::path::Path::new(".")).unwrap();
        let top = config.crates[0].release.as_ref().unwrap();
        let top_gh = top
            .github
            .as_ref()
            .expect("top-level crate's github block must be filled");
        assert_eq!(
            (top_gh.owner.as_str(), top_gh.name.as_str()),
            ("acme", "widget")
        );
        let member = config.workspaces.as_ref().unwrap()[0].crates[0]
            .release
            .as_ref()
            .unwrap();
        let member_gh = member
            .github
            .as_ref()
            .expect("workspace crate's github block must be filled");
        assert_eq!(
            (member_gh.owner.as_str(), member_gh.name.as_str()),
            ("acme", "widget")
        );
    });
}
/// The record of the repository's crates a workspace overlay keeps holds
/// the repository the remote names, whichever runs first: `release` and
/// `build` overlay and then detect, `check config`, the per-crate
/// publish-only loop and `promote` detect on the whole config and overlay
/// after. A crate outside the overlaid workspace is filled in the record
/// without a report of its own.
#[cfg(unix)]
#[test]
#[serial_test::serial(cwd)]
fn the_recorded_repository_crates_carry_the_detected_repository_in_either_order() {
    with_empty_git_repo_cwd(|| {
        anodizer_core::test_helpers::git_test_ok(
            &std::env::current_dir().unwrap(),
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/acme/widget.git",
            ],
        );
        let workspace =
            |name: &str, github: Option<anodizer_core::config::GitHubConfig>| WorkspaceConfig {
                name: name.to_string(),
                crates: vec![CrateConfig {
                    name: name.to_string(),
                    release: Some(anodizer_core::config::ReleaseConfig {
                        github,
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            };
        let config = Config {
            project_name: "x".to_string(),
            workspaces: Some(vec![
                workspace("app", None),
                workspace(
                    "operator",
                    Some(anodizer_core::config::GitHubConfig {
                        owner: String::new(),
                        name: String::new(),
                        token: Some("t".to_string()),
                    }),
                ),
            ]),
            ..Default::default()
        };
        for detect_first in [false, true] {
            let mut config = config.clone();
            let log = quiet_log();
            if detect_first {
                auto_detect_github(&mut config, &log, false, std::path::Path::new(".")).unwrap();
            }
            crate::commands::helpers::apply_workspace_scope(
                &mut config,
                None,
                &["app".to_string()],
                &log,
            )
            .unwrap();
            if !detect_first {
                auto_detect_github(&mut config, &log, false, std::path::Path::new(".")).unwrap();
            }
            let recorded: Vec<(String, String, String, Option<String>)> = config
                .repository_universe()
                .iter()
                .map(|c| {
                    let gh = c.release.as_ref().unwrap().github.as_ref().unwrap();
                    (
                        c.name.clone(),
                        gh.owner.clone(),
                        gh.name.clone(),
                        gh.token.clone(),
                    )
                })
                .collect();
            assert_eq!(
                recorded,
                vec![
                    ("app".into(), "acme".into(), "widget".into(), None),
                    (
                        "operator".into(),
                        "acme".into(),
                        "widget".into(),
                        Some("t".into())
                    ),
                ],
                "detect first: {detect_first}"
            );
            assert!(
                config.shares_release_repository("app"),
                "detect first: {detect_first}"
            );
        }
    });
}

/// An explicit block survives the inference pass untouched — owner, name
/// and the token override — even when the remote names a different
/// repository, while a block naming only `token` has owner and name filled
/// from the remote and keeps its token. Asked of a top-level crate and a
/// workspace member, for github, gitlab and gitea, each on an origin of its
/// own host.
#[cfg(unix)]
#[test]
#[serial_test::serial(cwd)]
fn auto_detect_github_keeps_an_explicit_block_and_its_token() {
    for (forge, origin) in [
        ("github", "https://github.com/acme/widget.git"),
        ("gitlab", "https://gitlab.com/acme/widget.git"),
        ("gitea", "https://gitea.mycorp.com/acme/widget.git"),
    ] {
        with_empty_git_repo_cwd(|| {
            add_origin(origin);
            let token = || Some("{{ .Env.RELEASE_TOKEN }}".to_string());
            let explicit = || anodizer_core::config::GitHubConfig {
                owner: "other-org".to_string(),
                name: "mirror".to_string(),
                token: token(),
            };
            let token_only = || anodizer_core::config::GitHubConfig {
                owner: String::new(),
                name: String::new(),
                token: token(),
            };
            let release = |block: anodizer_core::config::GitHubConfig, forge: &str| {
                let mut r = anodizer_core::config::ReleaseConfig::default();
                match forge {
                    "github" => r.github = Some(block),
                    "gitlab" => r.gitlab = Some(block),
                    _ => r.gitea = Some(block),
                }
                r
            };
            let read = |r: &anodizer_core::config::ReleaseConfig, forge: &str| {
                let block = match forge {
                    "github" => r.github.as_ref(),
                    "gitlab" => r.gitlab.as_ref(),
                    _ => r.gitea.as_ref(),
                }
                .unwrap();
                (block.owner.clone(), block.name.clone(), block.token.clone())
            };
            {
                let mut config = Config {
                    project_name: "x".to_string(),
                    gitea_urls: (forge == "gitea").then(|| {
                        anodizer_core::config::GiteaUrlsConfig {
                            api: Some("https://gitea.mycorp.com/api/v1".to_string()),
                            ..Default::default()
                        }
                    }),
                    crates: vec![
                        CrateConfig {
                            name: "explicit".to_string(),
                            release: Some(release(explicit(), forge)),
                            ..Default::default()
                        },
                        CrateConfig {
                            name: "token-only".to_string(),
                            release: Some(release(token_only(), forge)),
                            ..Default::default()
                        },
                    ],
                    workspaces: Some(vec![WorkspaceConfig {
                        name: "ws".to_string(),
                        crates: vec![CrateConfig {
                            name: "member".to_string(),
                            release: Some(release(token_only(), forge)),
                            ..Default::default()
                        }],
                        ..Default::default()
                    }]),
                    ..Default::default()
                };
                auto_detect_github(&mut config, &quiet_log(), false, std::path::Path::new("."))
                    .unwrap();
                assert_eq!(
                    read(config.crates[0].release.as_ref().unwrap(), forge),
                    ("other-org".to_string(), "mirror".to_string(), token()),
                    "{forge}: an explicit block must survive inference untouched"
                );
                let member = &config.workspaces.as_ref().unwrap()[0].crates[0];
                for crate_cfg in [&config.crates[1], member] {
                    assert_eq!(
                        read(crate_cfg.release.as_ref().unwrap(), forge),
                        ("acme".to_string(), "widget".to_string(), token()),
                        "{forge}: crate '{}' must take owner/name from the remote and keep its token",
                        crate_cfg.name
                    );
                }
            }
        });
    }
}

/// With no remote to read, a block that still leaves owner or name empty is
/// refused naming the crate, the forge and the empty field(s) in one
/// sentence, with the pronoun and the remedy matching what is empty; a
/// snapshot run tolerates the block on every forge with a warning, since
/// nothing publishes and an offline build still has to run.
#[cfg(unix)]
#[test]
#[serial_test::serial(cwd)]
fn auto_detect_github_refuses_an_unfilled_block_without_a_remote() {
    with_empty_git_repo_cwd(|| {
        let build = |forge: &str, owner: &str, name: &str| {
            let mut r = anodizer_core::config::ReleaseConfig::default();
            let block = anodizer_core::config::GitHubConfig {
                owner: owner.to_string(),
                name: name.to_string(),
                token: Some("{{ .Env.RELEASE_TOKEN }}".to_string()),
            };
            match forge {
                "github" => r.github = Some(block),
                "gitlab" => r.gitlab = Some(block),
                _ => r.gitea = Some(block),
            }
            Config {
                project_name: "x".to_string(),
                crates: vec![CrateConfig {
                    name: "app".to_string(),
                    release: Some(r),
                    ..Default::default()
                }],
                ..Default::default()
            }
        };
        auto_detect_github(
            &mut build("gitlab", "", "12345"),
            &quiet_log(),
            false,
            std::path::Path::new("."),
        )
        .expect("a gitlab project id with no namespace is not refused");
        for forge in ["github", "gitlab", "gitea"] {
            let err = auto_detect_github(
                &mut build(forge, "", "widget"),
                &quiet_log(),
                false,
                std::path::Path::new("."),
            )
            .unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "crate 'app': release.{forge} leaves owner empty and the `origin` remote \
                     could not supply it: set release.{forge}.owner or add an `origin` remote"
                ),
            );
            let err = auto_detect_github(
                &mut build(forge, "acme", ""),
                &quiet_log(),
                false,
                std::path::Path::new("."),
            )
            .unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "crate 'app': release.{forge} leaves name empty and the `origin` remote \
                     could not supply it: set release.{forge}.name or add an `origin` remote"
                ),
            );
            let err = auto_detect_github(
                &mut build(forge, "", ""),
                &quiet_log(),
                false,
                std::path::Path::new("."),
            )
            .unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "crate 'app': release.{forge} leaves owner and name empty and the `origin` \
                     remote could not supply them: set release.{forge}.owner and \
                     release.{forge}.name or add an `origin` remote"
                ),
            );
            let (log, capture) =
                StageLogger::with_capture("test", anodizer_core::log::Verbosity::Normal);
            auto_detect_github(
                &mut build(forge, "acme", ""),
                &log,
                true,
                std::path::Path::new("."),
            )
            .unwrap_or_else(|e| panic!("{forge}: a snapshot tolerates an unfilled block: {e}"));
            assert_eq!(
                capture.warn_count(),
                1,
                "{forge}: the snapshot warns once about the unfilled block"
            );
        }
    });
}

/// Add an `origin` remote to the repository the test swapped into.
fn add_origin(url: &str) {
    assert!(
        anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = std::process::Command::new("git");
                cmd.args(["remote", "add", "origin", url]);
                cmd
            },
            "git",
        )
        .status
        .success(),
        "git remote add must succeed"
    );
}

/// A config whose one crate carries a token-only block on `forge`, with the
/// forge's `*_urls.api` set when `api` is given.
fn token_only_config(forge: &str, api: Option<&str>) -> Config {
    let block = anodizer_core::config::GitHubConfig {
        owner: String::new(),
        name: String::new(),
        token: Some("{{ .Env.RELEASE_TOKEN }}".to_string()),
    };
    let mut release = anodizer_core::config::ReleaseConfig::default();
    let mut config = Config {
        project_name: "x".to_string(),
        ..Default::default()
    };
    match forge {
        "github" => {
            release.github = Some(block);
            config.github_urls = api.map(|api| anodizer_core::config::GitHubUrlsConfig {
                api: Some(api.to_string()),
                ..Default::default()
            });
        }
        "gitlab" => {
            release.gitlab = Some(block);
            config.gitlab_urls = api.map(|api| anodizer_core::config::GitLabUrlsConfig {
                api: Some(api.to_string()),
                ..Default::default()
            });
        }
        _ => {
            release.gitea = Some(block);
            config.gitea_urls = api.map(|api| anodizer_core::config::GiteaUrlsConfig {
                api: Some(api.to_string()),
                ..Default::default()
            });
        }
    }
    config.crates = vec![CrateConfig {
        name: "app".to_string(),
        release: Some(release),
        ..Default::default()
    }];
    config
}

/// `(owner, name)` of the one crate's block on `forge`.
fn forge_block(config: &Config, forge: &str) -> (String, String) {
    let release = config.crates[0].release.as_ref().unwrap();
    let block = match forge {
        "github" => release.github.as_ref(),
        "gitlab" => release.gitlab.as_ref(),
        _ => release.gitea.as_ref(),
    }
    .unwrap();
    (block.owner.clone(), block.name.clone())
}

/// A `github:` block on a GitHub Enterprise remote is filled from that
/// remote once `github_urls.api` names the Enterprise host, in the scp, the
/// https and the ssh-with-port spellings; without the API override the
/// github.com-only parse reads no remote and the block is refused, and so is
/// a github.com API host. An API base with a port of its own still names the
/// remote's host.
#[test]
#[serial_test::serial(cwd)]
fn auto_detect_github_fills_a_token_only_block_from_an_enterprise_remote() {
    with_empty_git_repo_cwd(|| {
        add_origin("ssh://git@ghe.corp:2222/o/r.git");
        let mut config = token_only_config("github", Some("https://ghe.corp:8443/api/v3"));
        auto_detect_github(&mut config, &quiet_log(), false, std::path::Path::new(".")).unwrap();
        assert_eq!(
            forge_block(&config, "github"),
            ("o".to_string(), "r".to_string()),
            "the ports differ and the hosts are one"
        );
    });
    for remote in [
        "git@github.mycorp.com:acme/widget.git",
        "https://github.mycorp.com/acme/widget.git",
        "ssh://git@github.mycorp.com:2222/acme/widget.git",
    ] {
        with_empty_git_repo_cwd(|| {
            add_origin(remote);
            let mut config = token_only_config("github", Some("https://github.mycorp.com/api/v3/"));
            auto_detect_github(&mut config, &quiet_log(), false, std::path::Path::new("."))
                .unwrap();
            assert_eq!(
                forge_block(&config, "github"),
                ("acme".to_string(), "widget".to_string()),
                "{remote}"
            );
            let gh = config.crates[0]
                .release
                .as_ref()
                .unwrap()
                .github
                .as_ref()
                .unwrap();
            assert_eq!(gh.token.as_deref(), Some("{{ .Env.RELEASE_TOKEN }}"));
            auto_detect_github(
                &mut token_only_config("github", None),
                &quiet_log(),
                false,
                std::path::Path::new("."),
            )
            .expect_err("without github_urls.api an Enterprise remote fills no github block");
            auto_detect_github(
                &mut token_only_config("github", Some("https://api.github.com/")),
                &quiet_log(),
                false,
                std::path::Path::new("."),
            )
            .expect_err("a github.com API host keeps the github.com-only parse");
        });
    }
}

/// A block is filled only from a remote on its own forge's host. A
/// github.com origin fills no `gitlab:` or `gitea:` block, a gitlab.com
/// origin fills no `github:` block, a self-hosted origin fills the block
/// whose `*_urls.api` names its host and no other; the refusal names the
/// host and the override, and a snapshot warns instead.
#[test]
#[serial_test::serial(cwd)]
fn auto_detect_github_fills_a_block_only_from_its_own_forges_host() {
    let filled = ("acme".to_string(), "widget".to_string());
    let refused = |config: &mut Config, forge: &str, host: &str| {
        let err =
            auto_detect_github(config, &quiet_log(), false, std::path::Path::new(".")).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "crate 'app': release.{forge} leaves owner and name empty and the `origin` \
                 remote's host '{host}' is not the {forge} host: set release.{forge}.owner and \
                 release.{forge}.name, or set {forge}_urls.api to the remote's host"
            )
        );
        let (log, capture) =
            StageLogger::with_capture("test", anodizer_core::log::Verbosity::Normal);
        auto_detect_github(config, &log, true, std::path::Path::new("."))
            .unwrap_or_else(|e| panic!("{forge}: a snapshot tolerates the unfilled block: {e}"));
        assert_eq!(capture.warn_count(), 1, "{forge}: the snapshot warns once");
    };
    with_empty_git_repo_cwd(|| {
        add_origin("https://github.com/acme/widget.git");
        refused(
            &mut token_only_config("gitlab", None),
            "gitlab",
            "github.com",
        );
        refused(&mut token_only_config("gitea", None), "gitea", "github.com");
    });
    with_empty_git_repo_cwd(|| {
        add_origin("https://gitlab.com/acme/widget.git");
        refused(
            &mut token_only_config("github", None),
            "github",
            "gitlab.com",
        );
        let mut config = token_only_config("gitlab", None);
        auto_detect_github(&mut config, &quiet_log(), false, std::path::Path::new(".")).unwrap();
        assert_eq!(forge_block(&config, "gitlab"), filled);
    });
    with_empty_git_repo_cwd(|| {
        add_origin("git@gitlab.mycorp.com:acme/widget.git");
        let mut config = token_only_config("gitlab", Some("https://gitlab.mycorp.com/api/v4"));
        auto_detect_github(&mut config, &quiet_log(), false, std::path::Path::new(".")).unwrap();
        assert_eq!(forge_block(&config, "gitlab"), filled);
        refused(
            &mut token_only_config("gitlab", None),
            "gitlab",
            "gitlab.mycorp.com",
        );
        refused(
            &mut token_only_config("github", Some("https://github.mycorp.com/api/v3")),
            "github",
            "gitlab.mycorp.com",
        );
    });
    with_empty_git_repo_cwd(|| {
        add_origin("https://gitea.mycorp.com/acme/widget.git");
        let mut config = token_only_config("gitea", Some("https://gitea.mycorp.com/api/v1"));
        auto_detect_github(&mut config, &quiet_log(), false, std::path::Path::new(".")).unwrap();
        assert_eq!(forge_block(&config, "gitea"), filled);
        refused(
            &mut token_only_config("gitea", None),
            "gitea",
            "gitea.mycorp.com",
        );
    });
}

/// The refusal names the remote's host only when it is not the forge's. A
/// remote on the forge's own host whose path names no repository
/// (`https://github.com/acme`) could not supply the fields, so the sentence is
/// the one a missing remote gets; the same holds for a gitlab.com remote and
/// a `gitlab:` block. A github.com remote beside a `github_urls.api` naming an
/// Enterprise host is on another host and is told so.
#[test]
#[serial_test::serial(cwd)]
fn the_refusal_names_the_remote_host_only_when_it_is_another_forges() {
    let could_not_supply = |forge: &str| {
        format!(
            "crate 'app': release.{forge} leaves owner and name empty and the `origin` remote \
             could not supply them: set release.{forge}.owner and release.{forge}.name or add \
             an `origin` remote"
        )
    };
    with_empty_git_repo_cwd(|| {
        add_origin("https://github.com/acme");
        let err = auto_detect_github(
            &mut token_only_config("github", None),
            &quiet_log(),
            false,
            std::path::Path::new("."),
        )
        .unwrap_err();
        assert_eq!(err.to_string(), could_not_supply("github"));
        let err = auto_detect_github(
            &mut token_only_config("github", Some("https://ghe.corp/api/v3")),
            &quiet_log(),
            false,
            std::path::Path::new("."),
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "crate 'app': release.github leaves owner and name empty and the `origin` remote's \
             host 'github.com' is not the github host: set release.github.owner and \
             release.github.name, or set github_urls.api to the remote's host"
        );
    });
    with_empty_git_repo_cwd(|| {
        add_origin("https://gitlab.com/acme");
        let err = auto_detect_github(
            &mut token_only_config("gitlab", None),
            &quiet_log(),
            false,
            std::path::Path::new("."),
        )
        .unwrap_err();
        assert_eq!(err.to_string(), could_not_supply("gitlab"));
    });
}

/// A `gitlab:` block with an empty owner is left as written when its name is
/// a numeric project id (`"12345"`) or a full path (`"group/sub/widget"`),
/// even with an origin that could fill the owner; a bare name (`"widget"`)
/// has its owner filled from the remote.
#[test]
#[serial_test::serial(cwd)]
fn auto_detect_github_leaves_a_gitlab_project_id_alone() {
    with_empty_git_repo_cwd(|| {
        add_origin("https://gitlab.com/acme/widget.git");
        for (name, want_owner) in [("12345", ""), ("group/sub/widget", ""), ("widget", "acme")] {
            let mut config = token_only_config("gitlab", None);
            let block = config.crates[0]
                .release
                .as_mut()
                .unwrap()
                .gitlab
                .as_mut()
                .unwrap();
            block.name = name.to_string();
            auto_detect_github(&mut config, &quiet_log(), false, std::path::Path::new("."))
                .unwrap();
            assert_eq!(
                forge_block(&config, "gitlab"),
                (want_owner.to_string(), name.to_string()),
                "{name}"
            );
        }
    });
}

/// The fill reaches a crate declared under `workspaces:` in a YAML config
/// loaded the way the pipeline loads it.
#[test]
#[serial_test::serial(cwd)]
fn auto_detect_github_fills_a_workspace_crate_loaded_from_yaml() {
    with_empty_git_repo_cwd(|| {
        add_origin("https://github.com/acme/widget.git");
        let yaml = "project_name: x\nworkspaces:\n  - name: ws\n    crates:\n      - name: a\n        release:\n          github:\n            token: \"x\"\n";
        let mut config =
            crate::pipeline::load_config_from_str(Path::new(".anodizer.yaml"), yaml).unwrap();
        auto_detect_github(&mut config, &quiet_log(), false, std::path::Path::new(".")).unwrap();
        let gh = config.workspaces.as_ref().unwrap()[0].crates[0]
            .release
            .as_ref()
            .unwrap()
            .github
            .as_ref()
            .unwrap();
        assert_eq!(
            (gh.owner.as_str(), gh.name.as_str(), gh.token.as_deref()),
            ("acme", "widget", Some("x"))
        );
    });
}

/// The "could not auto-detect GitHub repo" warning is for a crate whose
/// release block names NO forge: a GitLab project on a gitlab.com remote,
/// with its `gitlab:` block filled, is not told about GitHub.
#[cfg(unix)]
#[test]
#[serial_test::serial(cwd)]
fn auto_detect_github_does_not_warn_about_github_on_a_gitlab_project() {
    with_empty_git_repo_cwd(|| {
        assert!(
            std::process::Command::new("git")
                .args([
                    "remote",
                    "add",
                    "origin",
                    "https://gitlab.com/acme/widget.git"
                ])
                .status()
                .unwrap()
                .success(),
            "git remote add must succeed"
        );
        let build = |gitlab: bool| Config {
            project_name: "x".to_string(),
            crates: vec![CrateConfig {
                name: "app".to_string(),
                release: Some(anodizer_core::config::ReleaseConfig {
                    gitlab: gitlab.then(|| anodizer_core::config::GitHubConfig {
                        owner: "acme".to_string(),
                        name: "widget".to_string(),
                        token: None,
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }],
            ..Default::default()
        };
        let (log, capture) =
            StageLogger::with_capture("test", anodizer_core::log::Verbosity::Normal);
        auto_detect_github(&mut build(true), &log, false, std::path::Path::new(".")).unwrap();
        assert_eq!(
            capture.warn_count(),
            0,
            "a configured gitlab block is not a missing github one"
        );
        let (log, capture) =
            StageLogger::with_capture("test", anodizer_core::log::Verbosity::Normal);
        auto_detect_github(&mut build(false), &log, false, std::path::Path::new(".")).unwrap();
        assert_eq!(
            capture.warn_count(),
            1,
            "a release block naming no forge still warns"
        );
    });
}

/// The GitHub release page quotes the refusal a token-only block meets when
/// no `origin` remote can supply owner and name; the line has to be what the
/// inference pass produces for the documented config.
#[cfg(unix)]
#[test]
#[serial_test::serial(cwd)]
fn the_refusal_quoted_in_the_github_release_docs_is_what_the_inference_produces() {
    use crate::commands::check::config::tests::{
        quoted_error_lines, quoted_label_lines_in_section,
    };
    let quoted = quoted_label_lines_in_section("publish/github.md", "## Minimal config", "Error ");
    assert_eq!(
        quoted.len(),
        1,
        "the Minimal config section quotes one Error line: {quoted:?}"
    );
    // The page's other quoted Error lines are the release preflight abort,
    // held by `the_lines_quoted_in_the_release_preflight_docs_are_what_the_preflight_prints`
    // (crates/cli/tests/preflight_integration.rs), and the missing-token
    // error, held by `the_missing_token_error_quoted_in_the_github_docs_is_what_the_run_prints`.
    // The "Re-uploads onto an existing release" section's three are held by
    // `crates_sharing_a_release_that_disagree_are_refused_before_it_is_created`
    // and `a_second_run_over_a_live_release_uploads_only_what_it_does_not_hold_in_every_shape`
    // (crates/cli/tests/release_failure_record.rs). Another one fails here
    // until a test holds it too.
    let page = quoted_error_lines("publish/github.md");
    let preflight =
        quoted_label_lines_in_section("publish/github.md", "## Release preflight", "Error ");
    assert_eq!(preflight.len(), 1, "{preflight:?}");
    let auth = quoted_label_lines_in_section("publish/github.md", "## Authentication", "Error ");
    assert_eq!(auth.len(), 1, "{auth:?}");
    let reuploads = quoted_label_lines_in_section(
        "publish/github.md",
        "## Re-uploads onto an existing release",
        "Error ",
    );
    assert_eq!(reuploads.len(), 3, "{reuploads:?}");
    assert_eq!(
        page,
        [preflight, quoted.clone(), auth, reuploads].concat(),
        "every Error line on the page is in one of the four held sections"
    );
    with_empty_git_repo_cwd(|| {
        let mut config = Config {
            project_name: "myapp".to_string(),
            crates: vec![CrateConfig {
                name: "myapp".to_string(),
                release: Some(anodizer_core::config::ReleaseConfig {
                    github: Some(anodizer_core::config::GitHubConfig {
                        owner: String::new(),
                        name: String::new(),
                        token: Some("{{ .Env.RELEASE_GITHUB_TOKEN }}".to_string()),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }],
            ..Default::default()
        };
        let err = auto_detect_github(&mut config, &quiet_log(), false, std::path::Path::new("."))
            .unwrap_err();
        assert_eq!(vec![err.to_string()], quoted);
    });
}

/// The project root is the directory of the config `-f` names, made
/// canonical, even when a `Cargo.toml` sits above it: a crate `path:` is read
/// from the config's directory in every command.
#[test]
fn the_project_root_is_the_config_directory_even_below_a_cargo_root() {
    let tmp = tempfile::tempdir().unwrap();
    let root = std::path::absolute(tmp.path()).unwrap();
    std::fs::write(root.join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
    let sub = root.join("crates");
    std::fs::create_dir_all(&sub).unwrap();
    let cfg = sub.join(".anodizer.yaml");
    std::fs::write(&cfg, "project_name: x\n").unwrap();
    assert_eq!(
        project_root_for(Some(&cfg)).unwrap(),
        anodizer_core::path_util::canonicalize(&sub).unwrap()
    );
}

fn scope_crate(name: &str) -> CrateConfig {
    CrateConfig {
        name: name.to_string(),
        path: ".".to_string(),
        tag_template: Some(format!("{}-v{{{{ .Version }}}}", name)),
        ..Default::default()
    }
}

fn scope_mixed_config() -> Config {
    use anodizer_core::config::WorkspaceConfig;
    Config {
        project_name: "test".to_string(),
        crates: vec![scope_crate("top")],
        workspaces: Some(vec![
            WorkspaceConfig {
                name: "ws-a".to_string(),
                crates: vec![scope_crate("a-one"), scope_crate("a-two")],
                ..Default::default()
            },
            WorkspaceConfig {
                name: "ws-b".to_string(),
                crates: vec![scope_crate("b-one")],
                ..Default::default()
            },
        ]),
        ..Default::default()
    }
}

#[test]
fn resolve_workspace_found() {
    let config = scope_mixed_config();
    let ws = resolve_workspace(&config, "ws-b").unwrap();
    assert_eq!(ws.name, "ws-b");
    assert_eq!(ws.crates.len(), 1);
    assert_eq!(ws.crates[0].name, "b-one");
}

#[test]
fn resolve_workspace_not_found_lists_available() {
    let config = scope_mixed_config();
    let msg = resolve_workspace(&config, "nonexistent")
        .unwrap_err()
        .to_string();
    assert!(msg.contains("nonexistent"), "names the missing ws: {msg}");
    assert!(
        msg.contains("ws-a") && msg.contains("ws-b"),
        "lists available workspaces: {msg}"
    );
}

#[test]
fn resolve_workspace_no_workspaces_defined() {
    let config = Config {
        project_name: "test".to_string(),
        ..Default::default()
    };
    let msg = resolve_workspace(&config, "anything")
        .unwrap_err()
        .to_string();
    assert!(msg.contains("no workspaces defined"), "got: {msg}");
}

#[test]
fn infer_workspace_single_workspace_selection_infers() {
    let config = scope_mixed_config();
    let inferred =
        infer_workspace_for_selection(&config, &["a-one".to_string(), "a-two".to_string()])
            .expect("single-workspace selection must not error");
    assert_eq!(inferred.as_deref(), Some("ws-a"));
}

#[test]
fn infer_workspace_top_level_only_selection_is_untouched() {
    let config = scope_mixed_config();
    let inferred = infer_workspace_for_selection(&config, &["top".to_string()])
        .expect("top-level selection must not error");
    assert_eq!(inferred, None);
}

#[test]
fn infer_workspace_mixed_selection_errors_in_both_orderings() {
    let config = scope_mixed_config();
    // Both orderings must yield the SAME hard error: the decision comes
    // from the whole selection set, never from whichever name is first.
    let forward = infer_workspace_for_selection(&config, &["a-one".to_string(), "top".to_string()])
        .expect_err("workspace + top-level selection must error");
    let reversed =
        infer_workspace_for_selection(&config, &["top".to_string(), "a-one".to_string()])
            .expect_err("reversed ordering must error identically");
    for err in [&forward, &reversed] {
        let msg = err.to_string();
        assert!(
            msg.contains("'a-one' (workspace 'ws-a')") && msg.contains("'top' (top-level)"),
            "error must name each crate and its home; got: {msg}"
        );
    }
}

#[test]
fn infer_workspace_two_workspace_selection_errors() {
    let config = scope_mixed_config();
    let err = infer_workspace_for_selection(&config, &["a-one".to_string(), "b-one".to_string()])
        .expect_err("selection spanning two workspaces must error");
    let msg = err.to_string();
    assert!(
        msg.contains("workspace 'ws-a'") && msg.contains("workspace 'ws-b'"),
        "error must name both workspaces; got: {msg}"
    );
}

#[test]
fn validate_selection_rejects_unknown_names() {
    let config = scope_mixed_config();
    let err = validate_selection_against_universe(&config, &["nope".to_string()], None)
        .expect_err("an unknown --crate name must be a hard error");
    assert!(err.to_string().contains("nope"), "got: {err}");
    // Known names across the whole universe pass.
    validate_selection_against_universe(&config, &["top".to_string(), "b-one".to_string()], None)
        .expect("known names must validate");
}

#[test]
fn validate_selection_empty_universe_names_the_remediation() {
    let config = Config {
        project_name: "solo".to_string(),
        ..Default::default()
    };
    let err = validate_selection_against_universe(&config, &["alpha".to_string()], None)
        .expect_err("an empty crate universe must reject any --crate name");
    assert_eq!(
        err.to_string(),
        "--crate alpha: the configuration defines no crates; drop --crate to run at the \
             repo level, or add a `crates:` entry for 'alpha'"
    );
}

#[test]
fn merge_skip_stages_appends_only_missing_names() {
    let mut skips = vec!["publish".to_string()];
    merge_skip_stages(&mut skips, &["publish", "announce"]);
    merge_skip_stages(&mut skips, &["announce".to_string(), "blob".to_string()]);
    assert_eq!(skips, ["publish", "announce", "blob"]);
}

#[test]
fn validate_selection_names_workspace_scope_after_overlay() {
    let mut config = scope_mixed_config();
    let ws = config.workspaces.as_ref().unwrap()[0].clone();
    apply_workspace_overlay(&mut config, &ws);
    // Post-overlay the universe is ws-a only: a top-level crate name is
    // out of scope and the error must say WHY (the workspace scoping).
    let err = validate_selection_against_universe(&config, &["top".to_string()], Some("ws-a"))
        .expect_err("a crate outside the overlaid workspace must be rejected");
    let msg = err.to_string();
    assert!(
        msg.contains("ws-a") && msg.contains("top"),
        "error must name the workspace scope and the crate; got: {msg}"
    );
}

#[test]
fn apply_workspace_scope_infers_and_returns_skip() {
    use anodizer_core::config::WorkspaceConfig;
    let mut config = scope_mixed_config();
    config.workspaces.as_mut().unwrap()[0] = WorkspaceConfig {
        name: "ws-a".to_string(),
        crates: vec![scope_crate("a-one"), scope_crate("a-two")],
        skip: vec!["upx".to_string()],
        ..Default::default()
    };
    let log = StageLogger::new("test", anodizer_core::log::Verbosity::Quiet);
    let skip = apply_workspace_scope(&mut config, None, &["a-one".to_string()], &log)
        .expect("ws-member selection must infer its workspace");
    assert_eq!(skip, vec!["upx".to_string()], "workspace skip returned");
    assert!(
        config.workspaces.is_none(),
        "overlay must clear sibling workspaces"
    );
    let names: Vec<&str> = config.crates.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, vec!["a-one", "a-two"], "universe is ws-a's crates");
}

/// Seed one commit carrying every tag in `tags`, so a latest-tag probe per
/// family has something to find. Hermetic committer identity via env.
#[cfg(unix)]
fn with_multi_family_tags_repo_cwd(tags: &[&str], body: impl FnOnce()) {
    with_tagged_commits_repo_cwd(&[tags], body);
}

/// Seed one commit per entry in `commits`, tagging each with that entry's
/// tags, so a previous-tag look-back has an earlier commit to reach.
#[cfg(unix)]
fn with_tagged_commits_repo_cwd(commits: &[&[&str]], body: impl FnOnce()) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let git = |args: &[&str]| {
        let out = anodizer_core::test_helpers::output_with_spawn_retry(
            || {
                let mut cmd = std::process::Command::new("git");
                cmd.args(args)
                    .current_dir(dir)
                    .env("GIT_AUTHOR_NAME", "t")
                    .env("GIT_AUTHOR_EMAIL", "t@e")
                    .env("GIT_COMMITTER_NAME", "t")
                    .env("GIT_COMMITTER_EMAIL", "t@e");
                cmd
            },
            "git",
        );
        assert!(out.status.success(), "git {args:?} must succeed");
    };
    git(&["init", "-q"]);
    for (n, tags) in commits.iter().enumerate() {
        std::fs::write(dir.join("f.txt"), format!("v{n}\n")).unwrap();
        git(&["add", "f.txt"]);
        git(&["commit", "-q", "--allow-empty", "-m", "step"]);
        for tag in tags.iter() {
            git(&["tag", tag]);
        }
    }
    let _cwd = anodizer_core::test_helpers::CwdGuard::new(dir).unwrap();
    body();
}

/// The cfgd shape: three tracks, and the FIRST-declared one lags far behind
/// its siblings. A nightly creates its version from a base and reads no
/// tag at HEAD, so taking the first crate's base stamped every track with
/// `0.5.2` (incpatch of `crd-v0.5.1`) while the repo had shipped `v0.10.0`.
#[cfg(unix)]
#[test]
#[serial_test::serial(cwd)]
fn resolve_git_context_nightly_base_is_newest_across_tag_families() {
    with_multi_family_tags_repo_cwd(&["crd-v0.5.1", "v0.10.0", "operator-v0.8.0"], || {
        let config = multi_family_config();
        let opts = ContextOptions {
            nightly: true,
            ..Default::default()
        };
        let mut ctx = empty_env_ctx(&config, opts);
        resolve_git_context(&mut ctx, &config, &quiet_log()).expect("nightly resolve must succeed");
        assert_eq!(
            ctx.template_vars().get("Version").map(String::as_str),
            Some("0.10.0"),
            "the nightly base must be the newest tag across families",
        );
    });
}

/// The same holds for `--snapshot`, the other mode that synthesizes a
/// version from a base.
#[cfg(unix)]
#[test]
#[serial_test::serial(cwd)]
fn resolve_git_context_snapshot_base_is_newest_across_tag_families() {
    with_multi_family_tags_repo_cwd(&["crd-v0.5.1", "v0.10.0", "operator-v0.8.0"], || {
        let config = multi_family_config();
        let opts = ContextOptions {
            snapshot: true,
            ..Default::default()
        };
        let mut ctx = empty_env_ctx(&config, opts);
        resolve_git_context(&mut ctx, &config, &quiet_log())
            .expect("snapshot resolve must succeed");
        assert_eq!(
            ctx.template_vars().get("Version").map(String::as_str),
            Some("0.10.0"),
        );
    });
}

/// The crate that seeds the tag comes from DECLARATION order, so two spellings
/// of one `--crate` selection cannot seed two different tag families.
#[test]
fn first_covered_crate_ignores_the_order_the_crates_were_named_in() {
    let config = multi_family_config();
    for selection in [
        vec!["cfgd-operator".to_string(), "cfgd-crd".to_string()],
        vec!["cfgd-crd".to_string(), "cfgd-operator".to_string()],
    ] {
        let opts = ContextOptions {
            selected_crates: selection.clone(),
            ..Default::default()
        };
        let ctx = empty_env_ctx(&config, opts);
        assert_eq!(
            first_covered_crate(&ctx, &config).map(|c| c.name.as_str()),
            Some("cfgd-crd"),
            "selection {selection:?} must seed the first DECLARED crate",
        );
    }
}

/// The git context reads that same answer: a selection typed operator-first
/// still resolves the tag from the first declared crate's family.
#[cfg(unix)]
#[test]
#[serial_test::serial(cwd)]
fn resolve_git_context_seeds_the_first_declared_crate_of_the_selection() {
    with_multi_family_tags_repo_cwd(&["crd-v0.5.1", "v0.10.0", "operator-v0.8.0"], || {
        let config = multi_family_config();
        let opts = ContextOptions {
            selected_crates: vec!["cfgd-operator".to_string(), "cfgd-crd".to_string()],
            ..Default::default()
        };
        let mut ctx = empty_env_ctx(&config, opts);
        resolve_git_context(&mut ctx, &config, &quiet_log()).expect("stable resolve must succeed");
        assert_eq!(
            ctx.template_vars().get("Tag").map(String::as_str),
            Some("crd-v0.5.1"),
        );
    });
}

/// A stable run still anchors on the selected crate's own family: its tag
/// exists at HEAD and IS the release, so the newest-across-families rule
/// (which exists only to pick a synthesis BASE) must not reach it.
#[cfg(unix)]
#[test]
#[serial_test::serial(cwd)]
fn resolve_git_context_stable_run_keeps_the_selected_crates_family() {
    with_multi_family_tags_repo_cwd(&["crd-v0.5.1", "v0.10.0", "operator-v0.8.0"], || {
        let config = multi_family_config();
        let mut ctx = empty_env_ctx(&config, ContextOptions::default());
        resolve_git_context(&mut ctx, &config, &quiet_log()).expect("stable resolve must succeed");
        assert_eq!(
            ctx.template_vars().get("Tag").map(String::as_str),
            Some("crd-v0.5.1"),
        );
    });
}

/// A lockstep workspace creates ONE family, so every crate answers the same
/// probe and the nightly base is unchanged by the sweep.
#[cfg(unix)]
#[test]
#[serial_test::serial(cwd)]
fn resolve_git_context_nightly_lockstep_base_unchanged() {
    with_multi_family_tags_repo_cwd(&["v0.10.0"], || {
        let lockstep = |name: &str| CrateConfig {
            name: name.to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ Version }}".to_string()),
            ..Default::default()
        };
        let config = Config {
            project_name: "one".to_string(),
            crates: vec![lockstep("core"), lockstep("cli")],
            ..Default::default()
        };
        let opts = ContextOptions {
            nightly: true,
            ..Default::default()
        };
        let mut ctx = empty_env_ctx(&config, opts);
        resolve_git_context(&mut ctx, &config, &quiet_log()).expect("nightly resolve must succeed");
        assert_eq!(
            ctx.template_vars().get("Version").map(String::as_str),
            Some("0.10.0"),
        );
    });
}

/// The base's family bounds the previous-tag look-back, even when it differs
/// from the first-declared crate's family. A `0.10.0` base paired with a `crd-v` previous tag
/// yields a compare link and changelog window across two different tracks.
#[cfg(unix)]
#[test]
#[serial_test::serial(cwd)]
fn resolve_git_context_nightly_previous_tag_comes_from_the_base_family() {
    with_tagged_commits_repo_cwd(
        &[
            &["crd-v0.5.0", "v0.9.0"],
            &["crd-v0.5.1", "v0.10.0", "operator-v0.8.0"],
        ],
        || {
            let config = multi_family_config();
            let opts = ContextOptions {
                nightly: true,
                ..Default::default()
            };
            let mut ctx = empty_env_ctx(&config, opts);
            resolve_git_context(&mut ctx, &config, &quiet_log())
                .expect("nightly resolve must succeed");
            assert_eq!(
                ctx.git_info.as_ref().unwrap().previous_tag.as_deref(),
                Some("v0.9.0"),
                "the look-back must search the family the base came from",
            );
        },
    );
}

/// A track with no tags at all (the cfgd-schema shape) is simply skipped by
/// the probe — it must not veto the base the tagged tracks supply.
#[cfg(unix)]
#[test]
#[serial_test::serial(cwd)]
fn resolve_git_context_nightly_base_ignores_a_family_with_no_tags() {
    with_multi_family_tags_repo_cwd(&["crd-v0.5.1", "v0.10.0"], || {
        let mut config = multi_family_config();
        config.crates.push(CrateConfig {
            name: "cfgd-schema".to_string(),
            path: ".".to_string(),
            tag_template: Some("schema-v{{ Version }}".to_string()),
            ..Default::default()
        });
        let opts = ContextOptions {
            nightly: true,
            ..Default::default()
        };
        let mut ctx = empty_env_ctx(&config, opts);
        resolve_git_context(&mut ctx, &config, &quiet_log()).expect("nightly resolve must succeed");
        assert_eq!(
            ctx.template_vars().get("Version").map(String::as_str),
            Some("0.10.0"),
        );
    });
}

/// No family has a tag: a nightly still runs, off the documented `v0.0.0`
/// minimum, on a repo that has never released.
#[cfg(unix)]
#[test]
#[serial_test::serial(cwd)]
fn resolve_git_context_nightly_with_no_tags_at_all_falls_back_to_zero() {
    with_multi_family_tags_repo_cwd(&[], || {
        let config = multi_family_config();
        let opts = ContextOptions {
            nightly: true,
            ..Default::default()
        };
        let mut ctx = empty_env_ctx(&config, opts);
        resolve_git_context(&mut ctx, &config, &quiet_log()).expect("nightly resolve must succeed");
        assert_eq!(
            ctx.template_vars().get("Version").map(String::as_str),
            Some("0.0.0"),
            "the documented tagless minimum",
        );
        assert_eq!(
            ctx.git_info.as_ref().unwrap().previous_tag,
            None,
            "a repo with no tags has no previous tag — and so is never skipped \
             by nightly.skip_if_no_changes",
        );
    });
}

/// A LATER-declared track is the one that is ahead. Every track is stamped
/// with that track's base — one nightly run creates one version, and the
/// newest tag in the repository is the only base that is never stale for
/// any track.
#[cfg(unix)]
#[test]
#[serial_test::serial(cwd)]
fn resolve_git_context_nightly_base_follows_the_leading_track() {
    with_multi_family_tags_repo_cwd(&["crd-v0.5.1", "v0.10.0", "operator-v2.4.0"], || {
        let config = multi_family_config();
        let opts = ContextOptions {
            nightly: true,
            ..Default::default()
        };
        let mut ctx = empty_env_ctx(&config, opts);
        resolve_git_context(&mut ctx, &config, &quiet_log()).expect("nightly resolve must succeed");
        assert_eq!(
            ctx.template_vars().get("Version").map(String::as_str),
            Some("2.4.0"),
        );
        assert_eq!(
            ctx.git_info.as_ref().unwrap().previous_tag,
            None,
            "operator-v2.4.0 is the only tag in its family",
        );
    });
}

/// Every crate leaves `tag_template` UNSET: the family is the `<name>-v`
/// convention, so the tracks stay distinct and the base still resolves.
/// Collapsing them to a shared bare `v` would make the probe find nothing.
#[cfg(unix)]
#[test]
#[serial_test::serial(cwd)]
fn resolve_git_context_nightly_base_resolves_with_unset_tag_templates() {
    with_multi_family_tags_repo_cwd(&["cfgd-crd-v0.5.1", "cfgd-v0.10.0"], || {
        let bare = |name: &str| CrateConfig {
            name: name.to_string(),
            path: ".".to_string(),
            tag_template: None,
            ..Default::default()
        };
        let config = Config {
            project_name: "cfgd".to_string(),
            crates: vec![bare("cfgd-crd"), bare("cfgd")],
            ..Default::default()
        };
        assert!(
            config.mints_multiple_tag_families(),
            "unset templates must still resolve to DISTINCT families",
        );
        let opts = ContextOptions {
            nightly: true,
            ..Default::default()
        };
        let mut ctx = empty_env_ctx(&config, opts);
        resolve_git_context(&mut ctx, &config, &quiet_log()).expect("nightly resolve must succeed");
        assert_eq!(
            ctx.template_vars().get("Version").map(String::as_str),
            Some("0.10.0"),
        );
    });
}

/// Three tracks whose first-declared crate is the laggard.
fn multi_family_config() -> Config {
    let track = |name: &str, template: &str| CrateConfig {
        name: name.to_string(),
        path: ".".to_string(),
        tag_template: Some(template.to_string()),
        ..Default::default()
    };
    Config {
        project_name: "cfgd".to_string(),
        crates: vec![
            track("cfgd-crd", "crd-v{{ Version }}"),
            track("cfgd", "v{{ Version }}"),
            track("cfgd-operator", "operator-v{{ Version }}"),
        ],
        ..Default::default()
    }
}

fn release_on(forges: &[&str]) -> anodizer_core::config::ReleaseConfig {
    let repo = || {
        Some(anodizer_core::config::ScmRepoConfig {
            owner: "acme".to_string(),
            name: "app".to_string(),
            token: None,
        })
    };
    anodizer_core::config::ReleaseConfig {
        github: forges.contains(&"github").then(repo).flatten(),
        gitlab: forges.contains(&"gitlab").then(repo).flatten(),
        gitea: forges.contains(&"gitea").then(repo).flatten(),
        ..Default::default()
    }
}

fn config_releasing_on(forges: &[&str]) -> Config {
    Config {
        project_name: "p".to_string(),
        crates: vec![CrateConfig {
            name: "p".to_string(),
            release: Some(release_on(forges)),
            ..Default::default()
        }],
        ..Default::default()
    }
}

#[test]
fn the_release_blocks_pick_the_forge_only_when_no_forge_token_is_set() {
    let none = std::collections::HashMap::new();
    let empty = anodizer_core::env_source::MapEnvSource::new();
    for (forges, expected) in [
        (&["gitlab"][..], ScmTokenType::GitLab),
        (&["gitea"][..], ScmTokenType::Gitea),
        (&["github"][..], ScmTokenType::GitHub),
        (&["gitlab", "gitea"][..], ScmTokenType::GitHub),
        (&["gitlab", "github"][..], ScmTokenType::GitHub),
        (&[][..], ScmTokenType::GitHub),
    ] {
        assert_eq!(
            detect_forge(&config_releasing_on(forges), &empty, &none),
            expected,
            "release blocks {forges:?}"
        );
    }
    let gitlab_only = config_releasing_on(&["gitlab"]);
    let github_set = anodizer_core::env_source::MapEnvSource::new().with("GH_TOKEN", "ghp");
    assert_eq!(
        detect_forge(&gitlab_only, &github_set, &none),
        ScmTokenType::GitHub,
        "a GitHub token decides before the release blocks"
    );
    let github_file =
        std::collections::HashMap::from([("GITHUB_TOKEN".to_string(), "ghp_file".to_string())]);
    assert_eq!(
        detect_forge(&gitlab_only, &empty, &github_file),
        ScmTokenType::GitHub,
        "a GitHub token from a file decides before the release blocks"
    );
    let gitea_set = anodizer_core::env_source::MapEnvSource::new().with("GITEA_TOKEN", "t");
    assert_eq!(
        detect_forge(&gitlab_only, &gitea_set, &none),
        ScmTokenType::Gitea
    );
    let mut provider = config_releasing_on(&["gitlab"]);
    provider.release = Some(anodizer_core::config::ReleaseConfig {
        provider: Some(ForceTokenKind::GitHub),
        ..Default::default()
    });
    // Loading folds the top-level block into every crate's.
    anodizer_core::defaults_merge::apply_root_release(&mut provider);
    assert_eq!(
        detect_forge(&provider, &empty, &none),
        ScmTokenType::GitHub,
        "release.provider decides first"
    );
}

/// A run whose only release block is `release.gitlab:` or `release.gitea:`
/// and that holds no token is told which GitLab or Gitea source to set,
/// never the GitHub one.
#[cfg(unix)]
#[test]
#[serial_test::serial(setup_env)]
fn a_missing_token_on_a_gitlab_or_gitea_release_names_that_forge() {
    let home = tempfile::TempDir::new().unwrap();
    let home = home.path().to_string_lossy().to_string();
    for (forge, expected) in [
        (
            "gitlab",
            "no GitLab token found: set GITLAB_TOKEN, pass --token, or write the token to \
             ~/.config/anodizer/gitlab_token.",
        ),
        (
            "gitea",
            "no Gitea token found: set GITEA_TOKEN, pass --token, or write the token to \
             ~/.config/anodizer/gitea_token.",
        ),
    ] {
        let config = config_releasing_on(&[forge]);
        let mut ctx = ctx_with_env(&config, &[("HOME", &home)]);
        resolve_scm_token_type(&mut ctx, &config).expect("resolve the run token");
        let err = setup_env(&mut ctx, &config, &quiet_log())
            .expect_err("a release with no token must stop at the token check");
        assert_eq!(err.to_string(), expected, "release.{forge}");
    }
}

#[test]
fn forcing_a_forge_clears_every_variable_of_the_other_two() {
    assert_eq!(
        tokens_cleared_by_force(&ForceTokenKind::GitLab),
        vec![
            "ANODIZER_GITHUB_TOKEN",
            "GITHUB_TOKEN",
            "GH_TOKEN",
            "GITEA_TOKEN"
        ]
    );
    assert_eq!(
        tokens_cleared_by_force(&ForceTokenKind::Gitea),
        vec![
            "ANODIZER_GITHUB_TOKEN",
            "GITHUB_TOKEN",
            "GH_TOKEN",
            "GITLAB_TOKEN"
        ]
    );
    assert_eq!(
        tokens_cleared_by_force(&ForceTokenKind::GitHub),
        vec!["GITLAB_TOKEN", "GITEA_TOKEN"]
    );
}

/// The missing-token error the GitHub release page quotes for the list form
/// of `env_files` is the error a run with that config and no token stops at.
#[cfg(unix)]
#[test]
#[serial_test::serial(setup_env)]
fn the_missing_token_error_quoted_in_the_github_docs_is_what_the_run_prints() {
    use crate::commands::check::config::tests::quoted_label_lines_in_section;
    let quoted = quoted_label_lines_in_section("publish/github.md", "## Authentication", "Error ");
    assert_eq!(quoted.len(), 1, "{quoted:?}");
    let home = tempfile::TempDir::new().unwrap();
    let config = Config {
        env_files: Some(anodizer_core::config::EnvFilesConfig::List(vec![
            ".release.env".to_string(),
        ])),
        ..config_releasing_on(&["github"])
    };
    let mut ctx = ctx_with_env(&config, &[("HOME", &home.path().to_string_lossy())]);
    resolve_scm_token_type(&mut ctx, &config).expect("resolve the run token");
    let err = setup_env(&mut ctx, &config, &quiet_log()).expect_err("no token must stop the run");
    assert_eq!(vec![err.to_string()], quoted);
}

fn listed_env_files(dir: &std::path::Path, body: &str) -> anodizer_core::config::EnvFilesConfig {
    let path = dir.join(".env");
    std::fs::write(&path, body).unwrap();
    anodizer_core::config::EnvFilesConfig::List(vec![path.to_string_lossy().to_string()])
}

/// A token line in a listed env file is read only for the forge the run has
/// already chosen. A `GITLAB_TOKEN` line on a config whose only release
/// block is `release.github:` leaves the run on GitHub.
#[test]
fn an_env_file_token_line_never_picks_the_forge() {
    let dir = tempfile::TempDir::new().unwrap();
    let home = dir.path().to_string_lossy().to_string();
    let config = Config {
        env_files: Some(listed_env_files(dir.path(), "GITLAB_TOKEN=glpat_dotenv\n")),
        ..config_releasing_on(&["github"])
    };
    let mut ctx = ctx_with_env(&config, &[("HOME", &home)]);
    resolve_scm_token_type(&mut ctx, &config).expect("resolve the run token");
    assert_eq!(ctx.token_type, ScmTokenType::GitHub);
    assert_eq!(ctx.options.token, None, "a GitLab line is no GitHub token");

    let mut ctx = ctx_with_env_and_cli_token(&config, &[("HOME", &home)], "ghp_flag");
    resolve_scm_token_type(&mut ctx, &config).expect("resolve the run token");
    assert_eq!(ctx.token_type, ScmTokenType::GitHub);
    assert_eq!(ctx.options.token.as_deref(), Some("ghp_flag"));
}

/// The token order on every forge ends with the env-file line: a variable
/// beats it, and a blank variable falls through to it.
#[test]
fn a_variable_outranks_an_env_file_token_line_and_a_blank_one_falls_through() {
    let dir = tempfile::TempDir::new().unwrap();
    let home = dir.path().to_string_lossy().to_string();
    let env_files = listed_env_files(
        dir.path(),
        "GITHUB_TOKEN=ghp_dotenv\nGITLAB_TOKEN=glpat_dotenv\nGITEA_TOKEN=gitea_dotenv\n",
    );
    for (forge, kind, var, expected_var, expected_line) in [
        (
            "github",
            ScmTokenType::GitHub,
            "GH_TOKEN",
            "ghp_var",
            "ghp_dotenv",
        ),
        (
            "gitlab",
            ScmTokenType::GitLab,
            "GITLAB_TOKEN",
            "glpat_var",
            "glpat_dotenv",
        ),
        (
            "gitea",
            ScmTokenType::Gitea,
            "GITEA_TOKEN",
            "gitea_var",
            "gitea_dotenv",
        ),
    ] {
        let config = Config {
            env_files: Some(env_files.clone()),
            ..config_releasing_on(&[forge])
        };
        let mut ctx = ctx_with_env(&config, &[("HOME", &home), (var, expected_var)]);
        resolve_scm_token_type(&mut ctx, &config).expect("resolve the run token");
        assert_eq!(ctx.token_type, kind, "{forge}");
        assert_eq!(ctx.options.token.as_deref(), Some(expected_var), "{forge}");

        let mut ctx = ctx_with_env(&config, &[("HOME", &home), (var, "  ")]);
        resolve_scm_token_type(&mut ctx, &config).expect("resolve the run token");
        assert_eq!(ctx.token_type, kind, "{forge}");
        assert_eq!(ctx.options.token.as_deref(), Some(expected_line), "{forge}");
    }
}

/// The multiple-token check reads real variables only. A token line in a
/// listed env file is never a second forge token: not beside another
/// forge's variable, and not beside another line in the same file.
#[cfg(unix)]
#[test]
#[serial_test::serial(setup_env)]
fn an_env_file_token_line_is_never_a_second_forge_token() {
    let dir = tempfile::TempDir::new().unwrap();
    let home = dir.path().to_string_lossy().to_string();
    let cases = [
        (
            "GITHUB_TOKEN=ghp_dotenv\n",
            Some(("GITLAB_TOKEN", "glpat_env")),
            None,
            ScmTokenType::GitLab,
            "glpat_env",
        ),
        (
            "GITLAB_TOKEN=glpat_dotenv\n",
            Some(("GITHUB_TOKEN", "ghp_var")),
            None,
            ScmTokenType::GitHub,
            "ghp_var",
        ),
        (
            "GITHUB_TOKEN=ghp_dotenv\nGITLAB_TOKEN=glpat_dotenv\n",
            None,
            Some("ghp_flag"),
            ScmTokenType::GitHub,
            "ghp_flag",
        ),
    ];
    for (body, vars, cli_token, forge, token) in cases {
        let config = Config {
            env_files: Some(listed_env_files(dir.path(), body)),
            ..config_releasing_on(&["github"])
        };
        let mut env = vec![("HOME", home.as_str())];
        env.extend(vars);
        let mut ctx = ctx_with_env_inner(&config, &env, cli_token.map(str::to_string));
        resolve_scm_token_type(&mut ctx, &config).expect("resolve the run token");
        assert_eq!(ctx.token_type, forge, "{body:?} {vars:?}");
        assert_eq!(
            ctx.options.token.as_deref(),
            Some(token),
            "{body:?} {vars:?}"
        );
        setup_env(&mut ctx, &config, &quiet_log())
            .unwrap_or_else(|e| panic!("{body:?} {vars:?}: {e}"));
        assert!(
            std::env::vars().all(|(_, value)| !value.ends_with("_dotenv")),
            "{body:?} {vars:?}: an env-file line entered the process environment"
        );
    }
}

/// cfgd's shape: two workspaces in one repository, each crate with its own
/// `release:` block, and the repository-level producers (source archive,
/// source RPM, templated files, install script, built-in SBOM) declared at
/// the top level. The owner is the first crate with a release block across
/// the whole universe (`app`), and the overlay for `--crate op` narrows
/// `crates` to `[op]` without changing it.
fn two_workspace_repository_config(dist: &Path) -> Config {
    use anodizer_core::config::{
        InstallScriptConfig, ReleaseConfig, SbomConfig, SourceConfig, SrpmConfig,
        TemplateFileConfig,
    };
    let krate = |name: &str| CrateConfig {
        name: name.to_string(),
        path: ".".to_string(),
        tag_template: Some(format!("{name}-v{{{{ Version }}}}")),
        release: Some(ReleaseConfig::default()),
        ..Default::default()
    };
    let ws = |name: &str| WorkspaceConfig {
        name: name.to_string(),
        crates: vec![krate(name)],
        ..Default::default()
    };
    Config {
        project_name: "app".to_string(),
        dist: dist.to_path_buf(),
        workspaces: Some(vec![ws("app"), ws("op")]),
        source: Some(SourceConfig {
            enabled: Some(true),
            ..Default::default()
        }),
        srpms: Some(SrpmConfig {
            enabled: Some(true),
            ..Default::default()
        }),
        template_files: Some(vec![TemplateFileConfig {
            src: "install.sh.tmpl".to_string(),
            dst: "install.sh".to_string(),
            ..Default::default()
        }]),
        install_scripts: vec![InstallScriptConfig::default()],
        sboms: vec![SbomConfig::default()],
        ..Default::default()
    }
}

/// A per-crate run for a crate that does not own the repository builds and
/// registers none of the repository-level artifacts, and each stage says
/// why at `-v`. operator-v0.11.0 (cfgd, anodizer 0.30.0) shipped
/// `cfgd-0.11.0-source.tar.gz`, `cfgd-0.11.0-1.src.rpm`, `install.sh` and a
/// checksums file over them, because the owner was read after the overlay
/// had narrowed the universe to the operator. With nothing to checksum, the
/// checksum stage writes no file either.
#[test]
fn a_per_crate_run_for_a_non_owner_crate_produces_no_repository_level_artifact() {
    use anodizer_core::stage::Stage;
    let tmp = tempfile::tempdir().unwrap();
    let mut config = two_workspace_repository_config(&tmp.path().join("dist"));
    assert_eq!(config.release_owner_crate_name(), "app");
    let log = StageLogger::new("test", anodizer_core::log::Verbosity::Quiet);
    apply_workspace_scope(&mut config, None, &["op".to_string()], &log).expect("overlay op");
    let names: Vec<&str> = config.crates.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["op"], "the overlay narrowed the universe");
    assert_eq!(
        config.release_owner_crate_name(),
        "app",
        "the owner is the repository's, read before the overlay"
    );

    let options = ContextOptions {
        selected_crates: vec!["op".to_string()],
        verbose: true,
        project_root: Some(tmp.path().to_path_buf()),
        ..Default::default()
    };
    let mut ctx = Context::new(config, options);
    ctx.template_vars_mut().set("Version", "0.11.0");
    let capture = anodizer_core::log::LogCapture::new();
    ctx.with_log_capture(capture.clone());

    anodizer_stage_source::SourceStage
        .run(&mut ctx)
        .expect("source");
    anodizer_stage_srpm::SrpmStage.run(&mut ctx).expect("srpm");
    anodizer_stage_templatefiles::TemplateFilesStage
        .run(&mut ctx)
        .expect("templatefiles");
    anodizer_stage_install_script::InstallScriptStage
        .run(&mut ctx)
        .expect("install-script");
    anodizer_stage_sbom::SbomStage.run(&mut ctx).expect("sbom");
    anodizer_stage_checksum::ChecksumStage
        .run(&mut ctx)
        .expect("checksum");

    assert!(ctx.artifacts.all().is_empty(), "{:#?}", ctx.artifacts.all());
    let skips: Vec<String> = capture
        .printed_messages(anodizer_core::log::LogLevel::Verbose)
        .into_iter()
        .filter(|l| l.starts_with("skipped "))
        .collect();
    let reason = "owned by crate 'app', which this run does not release";
    assert_eq!(
        skips,
        [
            format!("skipped source archive — {reason}"),
            format!("skipped source RPM — {reason}"),
            format!("skipped templated files — {reason}"),
            format!("skipped install scripts — {reason}"),
            format!("skipped sboms[0] — {reason}"),
            "skipped checksums for crate 'op' — no checksummable artifacts".to_string(),
        ]
    );
    let dist = tmp.path().join("dist");
    assert!(
        !dist.exists() || std::fs::read_dir(&dist).unwrap().next().is_none(),
        "nothing is written to dist"
    );
}

/// The owner's own per-crate run, a lockstep run and a single-crate run all
/// produce the repository-level artifacts: the gate opens exactly when the
/// run acts on the owner crate.
#[test]
fn the_owner_lockstep_and_single_crate_runs_produce_the_repository_level_artifacts() {
    let tmp = tempfile::tempdir().unwrap();
    let log = StageLogger::new("test", anodizer_core::log::Verbosity::Quiet);

    let mut owner = two_workspace_repository_config(tmp.path());
    apply_workspace_scope(&mut owner, None, &["app".to_string()], &log).expect("overlay app");
    assert_eq!(owner.release_owner_crate_name(), "app");
    assert!(owner.runs_repository_level_artifacts(&["app".to_string()]));

    let mut op = two_workspace_repository_config(tmp.path());
    apply_workspace_scope(&mut op, None, &["op".to_string()], &log).expect("overlay op");
    assert!(!op.runs_repository_level_artifacts(&["op".to_string()]));

    let mut lockstep = two_workspace_repository_config(tmp.path());
    lockstep.crates = vec![scope_crate("core"), scope_crate("cli")];
    lockstep.workspaces = None;
    apply_workspace_scope(&mut lockstep, None, &[], &log).expect("no overlay");
    assert!(
        lockstep.repository_crates.is_none(),
        "no overlay, no record"
    );
    assert_eq!(lockstep.release_owner_crate_name(), "core");
    assert!(lockstep.runs_repository_level_artifacts(&[]));

    let mut single = two_workspace_repository_config(tmp.path());
    single.crates = vec![scope_crate("app")];
    single.workspaces = None;
    assert!(single.runs_repository_level_artifacts(&[]));
    assert!(single.runs_repository_level_artifacts(&["app".to_string()]));
}

/// The release reads each crate's latest tag by its whole template, so the
/// release tag `v1.2.0-linux` at HEAD is the Tag in every config mode, never
/// the `v1.2.0-rc.1-linux` before it; the synthesized-version base (snapshot)
/// reads the families the same way.
#[test]
#[serial_test::serial(cwd)]
fn resolve_git_context_reads_a_suffixed_family_release_over_its_rc_in_every_mode() {
    use anodizer_core::test_helpers::tag_families::{
        ModeFixture, suffixed_family_configs, suffixed_family_repo,
    };
    let repo = suffixed_family_repo();
    let _cwd = anodizer_core::test_helpers::CwdGuard::new(repo.path()).unwrap();
    for ModeFixture {
        mode,
        config,
        latest: expected,
    } in suffixed_family_configs()
    {
        for (krate, tag) in &expected {
            let opts = ContextOptions {
                selected_crates: vec![krate.clone()],
                project_root: Some(repo.path().to_path_buf()),
                ..Default::default()
            };
            let mut ctx = empty_env_ctx(&config, opts);
            resolve_git_context(&mut ctx, &config, &quiet_log())
                .unwrap_or_else(|e| panic!("{mode}/{krate}: {e:#}"));
            assert_eq!(
                ctx.template_vars().get("Tag").map(String::as_str),
                Some(tag.as_str()),
                "{mode}/{krate}"
            );
        }
        let opts = ContextOptions {
            snapshot: true,
            selected_crates: expected.iter().map(|(c, _)| c.clone()).collect(),
            project_root: Some(repo.path().to_path_buf()),
            ..Default::default()
        };
        let mut ctx = empty_env_ctx(&config, opts);
        resolve_git_context(&mut ctx, &config, &quiet_log())
            .unwrap_or_else(|e| panic!("{mode}/snapshot: {e:#}"));
        assert_eq!(
            ctx.git_info.as_ref().map(|gi| gi.tag.as_str()),
            Some(expected[0].1.as_str()),
            "{mode}/snapshot"
        );
    }
}

/// A family whose HEAD tags cannot be read is named in the warning, so a
/// workspace of several families says which one fell back to its newest
/// tag, in every config mode.
#[test]
#[serial_test::serial(cwd)]
fn a_family_whose_head_tags_cannot_be_read_is_named_in_the_warning_in_every_mode() {
    use anodizer_core::test_helpers::tag_families::{SCOPE_MODES, scope_mode_config};
    let not_a_repo = tempfile::tempdir().unwrap();
    let _cwd = anodizer_core::test_helpers::CwdGuard::new(not_a_repo.path()).unwrap();
    for mode in SCOPE_MODES {
        let config = scope_mode_config(mode, |_| {});
        let mut ctx = empty_env_ctx(&config, ContextOptions::default());
        let (log, capture) =
            StageLogger::with_capture("test", anodizer_core::log::Verbosity::Quiet);
        record_head_family_tags(&mut ctx, &config, &log);
        let warnings: Vec<String> = capture
            .all_messages()
            .into_iter()
            .filter(|(level, _)| *level == anodizer_core::log::LogLevel::Warn)
            .map(|(_, m)| m)
            .collect();
        let mut families: Vec<String> = config
            .crates
            .iter()
            .map(|c| c.tag_family_template())
            .collect();
        families.dedup();
        assert_eq!(warnings.len(), families.len(), "{mode}: {warnings:?}");
        for family in &families {
            let named = format!("error finding tags matching template '{family}': ");
            assert!(
                warnings.iter().any(|w| w.starts_with(&named)),
                "{mode}: {named} in {warnings:?}"
            );
        }
    }
}

/// A skip a workspace's `skip:` list puts in the run's `--skip` set names the
/// workspace in its skip line and its row, in every run shape that does so:
/// the `--workspace` overlay, the overlay a `--crate` selection infers, one
/// workspace listing it, and several workspaces all listing it. An entry the
/// operator also passed with `--skip` stays the operator's.
#[test]
fn a_skip_a_workspace_puts_in_the_run_names_the_workspace_in_every_run_shape() {
    use anodizer_core::publish_report::SkipReason;
    let ws = |name: &str, crates: &[&str]| WorkspaceConfig {
        name: name.to_string(),
        crates: crates.iter().map(|c| scope_crate(c)).collect(),
        skip: vec!["cargo".to_string(), "publish".to_string()],
        ..Default::default()
    };
    let two = Config {
        project_name: "test".to_string(),
        workspaces: Some(vec![ws("ws-a", &["a-one"]), ws("ws-b", &["b-one"])]),
        ..Default::default()
    };
    let one = Config {
        workspaces: Some(vec![ws("ws-a", &["a-one", "a-two"])]),
        ..two.clone()
    };
    let log = StageLogger::new("test", anodizer_core::log::Verbosity::Quiet);
    type Case<'a> = (&'a str, Config, Option<&'a str>, Vec<String>, &'a str);
    let cases: [Case; 4] = [
        (
            "--workspace",
            two.clone(),
            Some("ws-b"),
            vec![],
            "workspace 'ws-b'",
        ),
        (
            "--crate",
            two.clone(),
            None,
            vec!["a-one".to_string()],
            "workspace 'ws-a'",
        ),
        ("one workspace", one, None, vec![], "workspace 'ws-a'"),
        ("several workspaces", two, None, vec![], "every workspace"),
    ];
    for (shape, mut config, workspace, crates, source) in cases {
        let run_skip =
            workspace_skips_for_run(&mut config, workspace, &crates, "release", |_| true, &log)
                .expect(shape);
        assert_eq!(run_skip.source, source, "{shape}");
        assert_eq!(run_skip.tokens, ["cargo", "publish"], "{shape}");
        assert_eq!(
            workspace_run_skip(run_skip.clone(), &[]).reason("announce"),
            Some(format!("skipped announce — {source} skips publish")),
            "{shape}: a workspace that skips publish skips announce with it"
        );
        for (operator, line, reason) in [
            (
                vec![],
                format!("skipped cargo — {source} skips cargo"),
                SkipReason::WorkspaceSkipped,
            ),
            (
                vec!["cargo".to_string()],
                "skipped cargo — excluded via --skip".to_string(),
                SkipReason::Deselected,
            ),
        ] {
            let ctx = Context::new(
                config.clone(),
                ContextOptions {
                    skip_stages: vec!["cargo".to_string()],
                    workspace_run_skip: workspace_run_skip(run_skip.clone(), &operator),
                    ..Default::default()
                },
            );
            assert_eq!(ctx.deselected_reason("cargo"), line, "{shape} {operator:?}");
            assert_eq!(
                ctx.deselected_skip_reason("cargo"),
                reason,
                "{shape} {operator:?}"
            );
        }
    }
}

/// Every command's context is built by `command_context`, which roots it at
/// the config's directory, so `Context::project_dir` names that directory for
/// every command. A production `Context::new` anywhere else in the CLI would
/// build a context with no root.
#[test]
fn every_cli_context_is_built_rooted_by_command_context() {
    use anodizer_core::test_helpers::test_sources::production_corpus;
    let mut found = Vec::new();
    for source in production_corpus() {
        let path = source.path.to_string_lossy().replace('\\', "/");
        if !path.contains("crates/cli/src/") {
            continue;
        }
        for body in &source.bodies {
            let text = anodizer_core::test_helpers::test_sources::without_comments(body);
            let builds = text.match_indices("Context::new(").any(|(at, _)| {
                !text[..at]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
            });
            if builds && !text.contains("fn command_context(") {
                let head = body.lines().next().unwrap_or("").trim().to_string();
                found.push(format!("{path}: {head}"));
            }
        }
    }
    assert!(
        found.is_empty(),
        "these CLI bodies build a Context outside command_context, so it has no project root:\n{}",
        found.join("\n")
    );

    let root = Path::new("/work/repo");
    let ctx = command_context(Config::default(), ContextOptions::default(), root);
    assert_eq!(ctx.options.project_root.as_deref(), Some(root));
    assert_eq!(ctx.project_dir(), root);
    let other = Path::new("/elsewhere");
    let opts = ContextOptions {
        project_root: Some(other.to_path_buf()),
        ..Default::default()
    };
    let ctx = command_context(Config::default(), opts, root);
    assert_eq!(
        ctx.project_dir(),
        other,
        "a --project-root the command set is kept"
    );
}

/// The `-f` row of the CLI reference is generated from the flag's help, and
/// the how-it-works page states the same project root in prose; both are
/// held to what `enter_config_root` does.
#[test]
fn the_docs_state_that_a_config_run_reads_and_writes_in_its_directory() {
    use anodizer_core::test_helpers::docs_pages::read_docs_page;
    let cli = read_docs_page("reference/cli.md");
    let row = cli
        .lines()
        .find(|l| l.starts_with("| `--config` | `-f` |"))
        .expect("the -f row of the CLI reference");
    assert!(
        row.contains(
            "the command moves into that file's directory before it runs, so the run reads and writes as if started there"
        ),
        "{row}"
    );
    let page = read_docs_page("getting-started/how-it-works.md");
    let prose = page.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(
        prose.contains(
            "A run started with `-f <path>` behaves as if it were started in that file's directory"
        ),
        "how-it-works.md no longer states the project root of a -f run"
    );
    assert!(
        prose.contains(
            "A program that builds a `Context` itself through the `anodizer-core` crate gets no such move, so it sets `ContextOptions::project_root` to the directory of its config"
        ),
        "how-it-works.md no longer states that a library caller roots its context"
    );
    let quoted: Vec<&str> = page
        .split("```text\n")
        .skip(1)
        .filter_map(|block| block.split("```").next())
        .map(str::trim)
        .filter(|block| block.starts_with("a run context was built"))
        .collect();
    assert_eq!(
        quoted,
        [anodizer_core::context::UNROOTED_CONTEXT],
        "how-it-works.md quotes the panic of a context with no project root"
    );
}

/// Every production body that fires an `after` lane goes through
/// `run_release_after_lanes`, which fires them only on the run that runs
/// github-release; `run_after_lanes` itself is called by that gate and by
/// `anodizer build`, which publishes nothing and has no release leg to wait
/// for. A new caller of either, or a crate `After` lane run outside
/// `run_after_lanes`, fails here naming the body.
#[test]
fn every_after_lane_fires_through_the_release_gate() {
    use anodizer_core::test_helpers::test_sources::production_corpus;

    fn calls(rest: &str, word: &str) -> bool {
        rest.match_indices(word).any(|(at, _)| {
            !rest[..at]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_')
        })
    }
    fn fn_name(body: &str) -> &str {
        let header = body.lines().next().unwrap_or_default();
        let after = &header[header.find("fn ").map(|i| i + 3).unwrap_or(0)..];
        after
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .next()
            .unwrap_or_default()
    }

    let mut gate: Vec<String> = Vec::new();
    let mut direct: Vec<String> = Vec::new();
    let mut after_kind: Vec<String> = Vec::new();
    for source in production_corpus() {
        let file = source.path.to_string_lossy().replace('\\', "/");
        let tail = file.rsplit("crates/").next().unwrap_or(&file).to_string();
        for body in &source.bodies {
            let name = format!("{tail}::{}", fn_name(body));
            let rest: String = body.lines().skip(1).collect::<Vec<_>>().join("\n");
            if calls(&rest, "run_release_after_lanes(") {
                gate.push(name.clone());
            }
            if calls(&rest, "run_after_lanes(") {
                direct.push(name.clone());
            }
            // The enum's own home matches on its variants.
            if rest.contains("CrateLifecycleKind::After") && !tail.ends_with("hooks/crate_lanes.rs")
            {
                after_kind.push(name);
            }
        }
    }
    gate.sort();
    direct.sort();
    after_kind.sort();
    assert_eq!(
        gate,
        [
            "cli/src/commands/release/announce_only.rs::run",
            "cli/src/commands/release/pipeline_run.rs::finish_release",
            "cli/src/commands/release/publish_only/mod.rs::run",
            "cli/src/commands/release/publish_only/mod.rs::run_per_crate",
        ],
        "the bodies that fire the after lanes of a release"
    );
    assert_eq!(
        direct,
        [
            "cli/src/commands/build.rs::run_inside_always_bracket",
            "cli/src/commands/helpers/lifecycle_hooks.rs::run_release_after_lanes",
        ],
        "only the release gate and `anodizer build` fire the after lanes directly"
    );
    assert_eq!(
        after_kind,
        ["cli/src/commands/helpers/lifecycle_hooks.rs::run_after_lanes"],
        "a crate's after lane runs only inside run_after_lanes"
    );
}
