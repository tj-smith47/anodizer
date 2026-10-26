//! Every publisher with a rollback label answers the rollback gate from the
//! credentials its own rollback reads: each source the rollback accepts
//! makes the gate pass, and with none of them the gate names the label, in
//! a single crate, a lockstep workspace and per-crate tags.

use anodizer_core::config::{
    AurConfig, Config, CrateConfig, DockerHubConfig, GemFuryConfig, HomebrewConfig,
    HomebrewCoreConfig, IruConfig, KrewConfig, McpAuth, McpAuthMethod, NixConfig, NpmConfig,
    PublishConfig, PullRequestConfig, RepositoryConfig, SchemaEntry, SchemastoreConfig,
    ScoopConfig, WingetConfig,
};

use anodizer_core::MapEnvSource;
use anodizer_core::context::{Context, ContextOptions};
use anodizer_core::test_helpers::tag_families::{
    SCOPE_MODES, scope_mode_config, scope_mode_ctx, two_family_repo,
};

/// One credential source a rollback reads.
#[derive(Clone, Copy)]
enum Source {
    /// A variable in the run's environment.
    Env(&'static str),
    /// The run's own token (`--token`, a token file), as `options.token`.
    RunToken,
    /// A config field on every crate's publish block.
    Crate(fn(&mut CrateConfig)),
    /// A config field on the top-level block.
    Top(fn(&mut Config)),
}

struct Case {
    publisher: &'static str,
    label: &'static str,
    crate_block: fn(&mut CrateConfig),
    top_block: fn(&mut Config),
    /// What the run holds when no source is set; for AUR, a private key that
    /// renders blank, since a block with no key falls back to the host's ssh.
    bare_env: &'static [(&'static str, &'static str)],
    sources: &'static [Source],
}

const GITHUB_LADDER: [Source; 4] = [
    Source::Env("ANODIZER_GITHUB_TOKEN"),
    Source::Env("GITHUB_TOKEN"),
    Source::Env("GH_TOKEN"),
    Source::RunToken,
];

fn repo(name: &str) -> RepositoryConfig {
    RepositoryConfig {
        owner: Some("acme".to_string()),
        name: Some(name.to_string()),
        ..Default::default()
    }
}

fn publish(c: &mut CrateConfig) -> &mut PublishConfig {
    c.publish.get_or_insert_with(Default::default)
}

fn with_repo_token(r: &mut Option<RepositoryConfig>) {
    if let Some(r) = r.as_mut() {
        r.token = Some("repo-token".to_string());
    }
}

fn with_pr_token(r: &mut Option<RepositoryConfig>) {
    if let Some(r) = r.as_mut() {
        r.pull_request = Some(PullRequestConfig {
            token: Some("pr-token".to_string()),
            ..Default::default()
        });
    }
}

fn none(_: &mut Config) {}
fn no_crate(_: &mut CrateConfig) {}

fn homebrew(c: &mut CrateConfig) {
    publish(c).homebrew = Some(HomebrewConfig {
        repository: Some(repo("homebrew-tap")),
        ..Default::default()
    });
}
fn scoop(c: &mut CrateConfig) {
    publish(c).scoop = Some(ScoopConfig {
        repository: Some(repo("bucket")),
        ..Default::default()
    });
}
fn nix(c: &mut CrateConfig) {
    publish(c).nix = Some(NixConfig {
        repository: Some(repo("nur")),
        ..Default::default()
    });
}
fn krew(c: &mut CrateConfig) {
    publish(c).krew = Some(KrewConfig {
        repository: Some(repo("krew-index")),
        ..Default::default()
    });
}
fn winget(c: &mut CrateConfig) {
    publish(c).winget = Some(WingetConfig {
        publisher: Some("Acme".to_string()),
        repository: Some(repo("winget-pkgs")),
        ..Default::default()
    });
}
fn aur(c: &mut CrateConfig) {
    publish(c).aur = Some(AurConfig {
        git_url: Some(format!("ssh://aur@aur.archlinux.org/{}.git", c.name)),
        private_key: Some("{{ .Env.AUR_KEY }}".to_string()),
        ..Default::default()
    });
}
fn homebrew_core(c: &mut Config) {
    c.homebrew_cores = Some(vec![HomebrewCoreConfig {
        name: Some("app".to_string()),
        ..Default::default()
    }]);
}
fn schemastore(c: &mut Config) {
    c.schemastore = SchemastoreConfig {
        schemas: vec![SchemaEntry {
            name: "app".to_string(),
            file_match: vec!["*.app.json".to_string()],
            url: Some("https://example.com/app.schema.json".to_string()),
            ..Default::default()
        }],
        ..Default::default()
    };
}
fn mcp(c: &mut Config) {
    c.mcp.name = Some("io.github.acme/app".to_string());
    c.mcp.auth = McpAuth {
        method: McpAuthMethod::Github,
        token: String::new(),
    };
}
fn npm(c: &mut Config) {
    c.npms = Some(vec![NpmConfig {
        name: Some("app".to_string()),
        ..Default::default()
    }]);
}
fn iru(c: &mut Config) {
    c.iru = IruConfig {
        url: Some("https://iru.example.com".to_string()),
        ..Default::default()
    };
}
fn gemfury(c: &mut Config) {
    c.gemfury = Some(vec![GemFuryConfig {
        account: Some("acme".to_string()),
        ..Default::default()
    }]);
}
fn dockerhub(c: &mut Config) {
    c.dockerhub = Some(vec![DockerHubConfig {
        username: Some("acme".to_string()),
        images: Some(vec!["acme/app".to_string()]),
        ..Default::default()
    }]);
}

fn cases() -> Vec<Case> {
    macro_rules! github_case {
        ($name:literal, $label:literal, $block:ident, $field:ident, $var:literal, $pr:expr) => {{
            let mut sources = GITHUB_LADDER.to_vec();
            sources.push(Source::Env($var));
            sources.push(Source::Crate(|c| {
                if let Some(b) = c.publish.as_mut().and_then(|p| p.$field.as_mut()) {
                    with_repo_token(&mut b.repository);
                }
            }));
            if $pr {
                sources.push(Source::Crate(|c| {
                    if let Some(b) = c.publish.as_mut().and_then(|p| p.$field.as_mut()) {
                        with_pr_token(&mut b.repository);
                    }
                }));
            }
            Case {
                publisher: $name,
                label: $label,
                crate_block: $block,
                top_block: none,
                bare_env: &[],
                sources: Vec::leak(sources),
            }
        }};
    }
    let mut homebrew_core_sources = GITHUB_LADDER.to_vec();
    homebrew_core_sources.extend([
        Source::Env("HOMEBREW_CORE_GITHUB_TOKEN"),
        Source::Env("COMMITTER_TOKEN"),
        Source::Top(|c| {
            for e in c.homebrew_cores.iter_mut().flatten() {
                e.repository = Some(RepositoryConfig {
                    token: Some("repo-token".to_string()),
                    ..Default::default()
                });
            }
        }),
        Source::Top(|c| {
            for e in c.homebrew_cores.iter_mut().flatten() {
                let mut r = Some(RepositoryConfig::default());
                with_pr_token(&mut r);
                e.repository = r;
            }
        }),
    ]);
    let mut schemastore_sources = GITHUB_LADDER.to_vec();
    schemastore_sources.extend([
        Source::Env("SCHEMASTORE_TOKEN"),
        Source::Top(|c| {
            c.schemastore.repository = Some(RepositoryConfig {
                token: Some("repo-token".to_string()),
                ..Default::default()
            });
        }),
        Source::Top(|c| {
            let mut r = Some(RepositoryConfig::default());
            with_pr_token(&mut r);
            c.schemastore.repository = r;
        }),
    ]);
    vec![
        github_case!(
            "homebrew",
            "GITHUB_TOKEN contents:write",
            homebrew,
            homebrew,
            "HOMEBREW_TAP_TOKEN",
            false
        ),
        github_case!(
            "scoop",
            "GITHUB_TOKEN contents:write",
            scoop,
            scoop,
            "SCOOP_BUCKET_TOKEN",
            false
        ),
        github_case!(
            "nix",
            "GITHUB_TOKEN contents:write",
            nix,
            nix,
            "NIX_PKGS_TOKEN",
            false
        ),
        github_case!(
            "krew",
            "GITHUB_TOKEN pull_request:write",
            krew,
            krew,
            "KREW_INDEX_TOKEN",
            true
        ),
        github_case!(
            "winget",
            "GITHUB_TOKEN pull_request:write",
            winget,
            winget,
            "WINGET_PKGS_TOKEN",
            true
        ),
        Case {
            publisher: "homebrew-core",
            label: "",
            crate_block: no_crate,
            top_block: homebrew_core,
            bare_env: &[],
            sources: Vec::leak(homebrew_core_sources),
        },
        Case {
            publisher: "schemastore",
            label: "",
            crate_block: no_crate,
            top_block: schemastore,
            bare_env: &[],
            sources: Vec::leak(schemastore_sources),
        },
        Case {
            publisher: "aur",
            label: "",
            crate_block: aur,
            top_block: none,
            bare_env: &[("AUR_KEY", "  ")],
            sources: &[
                Source::Env("AUR_KEY"),
                Source::Crate(|c| {
                    if let Some(a) = c.publish.as_mut().and_then(|p| p.aur.as_mut()) {
                        a.git_ssh_command = Some("ssh -i /keys/aur".to_string());
                    }
                }),
                Source::Crate(|c| {
                    if let Some(a) = c.publish.as_mut().and_then(|p| p.aur.as_mut()) {
                        a.private_key = None;
                    }
                }),
            ],
        },
        Case {
            publisher: "mcp",
            label: "",
            crate_block: no_crate,
            top_block: mcp,
            bare_env: &[],
            sources: &[
                Source::Env("MCP_GITHUB_TOKEN"),
                Source::Top(|c| c.mcp.auth.token = "mcp-token".to_string()),
            ],
        },
        Case {
            publisher: "npm",
            label: "",
            crate_block: no_crate,
            top_block: npm,
            bare_env: &[],
            sources: &[
                Source::Env("NPM_TOKEN"),
                Source::Top(|c| {
                    for e in c.npms.iter_mut().flatten() {
                        e.token = Some("npm-token".to_string());
                    }
                }),
            ],
        },
        Case {
            publisher: "iru",
            label: "",
            crate_block: no_crate,
            top_block: iru,
            bare_env: &[],
            sources: &[
                Source::Env("IRU_API_TOKEN"),
                Source::Top(|c| c.iru.api_token = Some("iru-token".to_string())),
            ],
        },
        Case {
            publisher: "gemfury",
            label: "",
            crate_block: no_crate,
            top_block: gemfury,
            bare_env: &[],
            sources: &[
                Source::Env("FURY_API_TOKEN"),
                Source::Top(|c| {
                    for e in c.gemfury.iter_mut().flatten() {
                        e.api_token = Some("fury-token".to_string());
                    }
                }),
            ],
        },
        Case {
            publisher: "dockerhub",
            label: "",
            crate_block: no_crate,
            top_block: dockerhub,
            bare_env: &[],
            sources: &[Source::Env("DOCKER_PASSWORD")],
        },
    ]
}

fn gate_ctx(repo: &std::path::Path, mode: &str, case: &Case, source: Option<Source>) -> Context {
    let crate_edit = match source {
        Some(Source::Crate(f)) => Some(f),
        _ => None,
    };
    let block = case.crate_block;
    let mut config = scope_mode_config(mode, |c| {
        block(c);
        if let Some(f) = crate_edit {
            f(c);
        }
    });
    (case.top_block)(&mut config);
    if let Some(Source::Top(f)) = source {
        f(&mut config);
    }
    let options = ContextOptions {
        token: matches!(source, Some(Source::RunToken)).then(|| "run-token".to_string()),
        ..Default::default()
    };
    let mut ctx = scope_mode_ctx(repo, config, options);
    let mut pairs: Vec<(&str, &str)> = case.bare_env.to_vec();
    if let Some(Source::Env(var)) = source {
        pairs.retain(|(k, _)| *k != var);
        pairs.push((var, "secret-value"));
    }
    let mut env = MapEnvSource::new();
    for (k, v) in &pairs {
        env = env.with(*k, *v);
        // A `{{ .Env.X }}` template reads the template variables, which the
        // env source does not feed.
        ctx.template_vars_mut().set_env(k, v);
    }
    ctx.set_env_source(env);
    ctx
}

fn gate(ctx: &Context, name: &str) -> Option<&'static str> {
    let publishers = crate::registry::configured_publishers(ctx);
    let p = publishers
        .iter()
        .find(|p| p.name() == name)
        .unwrap_or_else(|| panic!("{name} is not registered"));
    p.missing_rollback_scope(ctx)
}

#[test]
fn every_labeled_publisher_gate_accepts_each_source_its_rollback_reads_in_every_config_mode() {
    let repo = two_family_repo();
    for case in cases() {
        for mode in SCOPE_MODES {
            let bare = gate(&gate_ctx(repo.path(), mode, &case, None), case.publisher);
            let label = bare.unwrap_or_else(|| {
                panic!(
                    "{} ({mode}): no credential set, yet the gate passed",
                    case.publisher
                )
            });
            if !case.label.is_empty() {
                assert_eq!(label, case.label, "{} ({mode})", case.publisher);
            }
            for (i, source) in case.sources.iter().enumerate() {
                let ctx = gate_ctx(repo.path(), mode, &case, Some(*source));
                assert_eq!(
                    gate(&ctx, case.publisher),
                    None,
                    "{} ({mode}): source #{i} is read by the rollback but not by its gate",
                    case.publisher
                );
            }
        }
    }
}

/// A cargo gate context: every crate publishes to `registry` (crates.io for
/// `None`), and `CARGO_HOME` and `HOME` point into `home`, so the host's own
/// cargo credentials are never read.
fn cargo_ctx(
    repo: &std::path::Path,
    home: &std::path::Path,
    mode: &str,
    registry: Option<&str>,
    env: &[(&str, &str)],
) -> Context {
    let config = scope_mode_config(mode, |c| {
        publish(c).cargo = Some(anodizer_core::config::CargoPublishConfig {
            registry: registry.map(str::to_string),
            ..Default::default()
        });
    });
    let mut ctx = scope_mode_ctx(repo, config, ContextOptions::default());
    let cargo_home = home.join("cargo-home");
    let mut source = MapEnvSource::new()
        .with("CARGO_HOME", cargo_home.to_str().unwrap())
        .with("HOME", home.to_str().unwrap());
    for (k, v) in env {
        source = source.with(*k, *v);
    }
    ctx.set_env_source(source);
    ctx
}

fn cargo_record(registry: Option<&str>) -> anodizer_core::PublishEvidence {
    let mut evidence = anodizer_core::PublishEvidence::new("cargo");
    evidence.extra = crate::cargo::encode_cargo_yank_targets(&[crate::cargo::CargoYankTarget {
        name: "app".to_string(),
        version: "2.0.0".to_string(),
        registry: registry.map(str::to_string),
        index: None,
    }]);
    evidence
}

/// The cargo gate, for the config and for a recorded run, accepts every
/// credential `cargo yank` reads for the target's registry, and names the
/// label when there is none.
#[test]
fn the_cargo_gate_accepts_every_credential_cargo_yank_reads_in_every_config_mode() {
    let repo = two_family_repo();
    let cargo = crate::cargo::CargoPublisher::new();
    let label = Some("CARGO_REGISTRY_TOKEN yank");
    for mode in SCOPE_MODES {
        for registry in [None, Some("corp-reg")] {
            let what = format!("{mode}, registry {registry:?}");
            let gates = |ctx: &mut Context| {
                (
                    anodizer_core::Publisher::missing_rollback_scope(&cargo, ctx),
                    anodizer_core::Publisher::missing_rollback_scope_for(
                        &cargo,
                        ctx,
                        &cargo_record(registry),
                    ),
                )
            };
            let home = tempfile::tempdir().unwrap();
            let mut bare = cargo_ctx(repo.path(), home.path(), mode, registry, &[]);
            assert_eq!(gates(&mut bare), (label, label), "{what}: no credential");

            let mut env_sources = vec!["CARGO_REGISTRY_TOKEN"];
            if registry.is_some() {
                env_sources.push("CARGO_REGISTRIES_CORP_REG_TOKEN");
            }
            for var in env_sources {
                let mut ctx = cargo_ctx(repo.path(), home.path(), mode, registry, &[(var, "tok")]);
                assert_eq!(gates(&mut ctx), (None, None), "{what}: {var}");
            }
            let mut blank = cargo_ctx(
                repo.path(),
                home.path(),
                mode,
                registry,
                &[("CARGO_REGISTRY_TOKEN", "  ")],
            );
            assert_eq!(gates(&mut blank), (label, label), "{what}: a blank token");

            let table = match registry {
                None => "[registry]".to_string(),
                Some(name) => format!("[registries.{name}]"),
            };
            for file in ["credentials.toml", "credentials", "config.toml", "config"] {
                let home = tempfile::tempdir().unwrap();
                let dir = home.path().join("cargo-home");
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join(file), format!("{table}\ntoken = \"stored\"\n")).unwrap();
                let mut ctx = cargo_ctx(repo.path(), home.path(), mode, registry, &[]);
                assert_eq!(gates(&mut ctx), (None, None), "{what}: a token in {file}");
            }

            // A token stored for another registry authenticates nothing here.
            let home = tempfile::tempdir().unwrap();
            let dir = home.path().join("cargo-home");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("credentials.toml"),
                "[registries.other]\ntoken = \"stored\"\n",
            )
            .unwrap();
            let mut ctx = cargo_ctx(repo.path(), home.path(), mode, registry, &[]);
            assert_eq!(
                gates(&mut ctx),
                (label, label),
                "{what}: another registry's token"
            );
        }
    }
}
