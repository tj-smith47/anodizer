//! A checkout whose tag families carry text after the version placeholder,
//! with a config of it in each config mode, for the readers of a family's
//! latest tag.

use super::git_test_ok;
use crate::config::{Config, CrateConfig};

/// The commits of [`suffixed_family_repo`], oldest first, with the tags each
/// one carries. Every commit changes `app/lib.rs` and `core/lib.rs`, so a
/// range from the rc tag holds a change of both crates and a range from the
/// release tag holds none.
const COMMITS: [(&str, [&str; 2]); 3] = [
    ("first", ["v1.1.0-linux", "core-v1.1.0-linux"]),
    ("rc", ["v1.2.0-rc.1-linux", "core-v1.2.0-rc.1-linux"]),
    ("release", ["v1.2.0-linux", "core-v1.2.0-linux"]),
];

/// A repository whose HEAD carries `v1.2.0-linux` and `core-v1.2.0-linux`,
/// one commit after `v1.2.0-rc.1-linux` and `core-v1.2.0-rc.1-linux`. A reader
/// that takes `-linux` for a prerelease ranks the rc (`rc` > `linux`) above
/// the release.
pub fn suffixed_family_repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().expect("tempdir");
    let dir = repo.path();
    git_test_ok(dir, &["init", "-q"]);
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\n").expect("write Cargo.toml");
    for (i, (message, tags)) in COMMITS.iter().enumerate() {
        for name in ["app", "core"] {
            std::fs::create_dir_all(dir.join(name)).expect("create crate dir");
            std::fs::write(dir.join(name).join("lib.rs"), format!("// {i}\n"))
                .expect("write lib.rs");
        }
        git_test_ok(dir, &["add", "-A"]);
        git_test_ok(dir, &["commit", "-q", "-m", message]);
        for tag in tags {
            git_test_ok(dir, &["tag", tag]);
        }
    }
    repo
}

/// A config of [`suffixed_family_repo`] in one config mode.
pub struct ModeFixture {
    /// `single-crate`, `lockstep` or `per-crate`.
    pub mode: &'static str,
    pub config: Config,
    /// Each crate with the tag its family's latest-tag search finds.
    pub latest: Vec<(String, String)>,
}

/// One config per config mode over [`suffixed_family_repo`]; the latest tag
/// of every crate is its family's release tag.
pub fn suffixed_family_configs() -> Vec<ModeFixture> {
    let krate = |name: &str, template: &str| CrateConfig {
        name: name.to_string(),
        path: name.to_string(),
        tag_template: Some(template.to_string()),
        ..Default::default()
    };
    let config = |crates: Vec<CrateConfig>| Config {
        project_name: "app".to_string(),
        crates,
        ..Default::default()
    };
    let expect = |pairs: &[(&str, &str)]| {
        pairs
            .iter()
            .map(|(c, t)| (c.to_string(), t.to_string()))
            .collect::<Vec<_>>()
    };
    vec![
        ModeFixture {
            mode: "single-crate",
            config: config(vec![krate("app", "v{{ Version }}-linux")]),
            latest: expect(&[("app", "v1.2.0-linux")]),
        },
        ModeFixture {
            mode: "lockstep",
            config: config(vec![
                krate("app", "v{{ Version }}-linux"),
                krate("core", "v{{ Version }}-linux"),
            ]),
            latest: expect(&[("app", "v1.2.0-linux"), ("core", "v1.2.0-linux")]),
        },
        ModeFixture {
            mode: "per-crate",
            config: config(vec![
                krate("app", "v{{ Version }}-linux"),
                krate("core", "core-v{{ Version }}-linux"),
            ]),
            latest: expect(&[("app", "v1.2.0-linux"), ("core", "core-v1.2.0-linux")]),
        },
    ]
}

/// The three config modes a crate-scope test runs in.
pub const SCOPE_MODES: [&str; 3] = ["single", "lockstep", "per-crate"];

/// A repository whose first commit carries `core-v0.9.0`, `app-v1.9.0` and
/// `v0.9.0`, and whose HEAD carries `core-v1.0.0`, `app-v2.0.0` and `v1.0.0`.
pub fn two_family_repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().expect("tempdir");
    let dir = repo.path();
    git_test_ok(dir, &["init", "-q"]);
    for (message, tags) in [
        ("first", ["core-v0.9.0", "app-v1.9.0", "v0.9.0"]),
        ("second", ["core-v1.0.0", "app-v2.0.0", "v1.0.0"]),
    ] {
        git_test_ok(dir, &["commit", "-q", "--allow-empty", "-m", message]);
        for tag in tags {
            git_test_ok(dir, &["tag", tag]);
        }
    }
    repo
}

/// [`two_family_repo`]'s config in `mode` (one of [`SCOPE_MODES`]): `app`
/// alone, `core` and `app` sharing `v{{ .Version }}`, or `core` and `app`
/// each under its own tag. Each crate is built with `with` applied, so a
/// test adds the stage's own config block.
pub fn scope_mode_config(mode: &str, with: impl Fn(&mut CrateConfig)) -> Config {
    let krate = |name: &str, template: &str| {
        let mut c = CrateConfig {
            name: name.to_string(),
            path: ".".to_string(),
            tag_template: Some(template.to_string()),
            ..Default::default()
        };
        with(&mut c);
        c
    };
    let crates = match mode {
        "single" => vec![krate("app", "v{{ .Version }}")],
        "lockstep" => vec![
            krate("core", "v{{ .Version }}"),
            krate("app", "v{{ .Version }}"),
        ],
        "per-crate" => vec![
            krate("core", "core-v{{ .Version }}"),
            krate("app", "app-v{{ .Version }}"),
        ],
        other => panic!("unknown mode {other}"),
    };
    Config {
        project_name: "demo".to_string(),
        crates,
        ..Default::default()
    }
}

/// A context over `root` for `config` whose root scope is the release of the
/// first crate, the way the release stage leaves it: `core-v1.0.0` per crate,
/// `v1.0.0` otherwise. Each family's tag at HEAD is recorded as the run's
/// git-context resolution records it.
pub fn scope_mode_ctx(
    root: &std::path::Path,
    config: Config,
    options: crate::context::ContextOptions,
) -> crate::context::Context {
    mode_ctx(root, config, options, "core-v1.0.0", "v1.0.0")
}

/// A repository whose first commit carries `core-v2023.12.01`,
/// `app-v2023.12.01` and `v2023.12.01`, and whose HEAD carries
/// `core-v2024.01.15`, `app-v2024.02.03` and `v2024.01.15`: tags whose text
/// differs from the normalized version (`2024.1.15`, `2024.2.3`).
pub fn padded_family_repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().expect("tempdir");
    let dir = repo.path();
    git_test_ok(dir, &["init", "-q"]);
    for (message, tags) in [
        (
            "first",
            ["core-v2023.12.01", "app-v2023.12.01", "v2023.12.01"],
        ),
        (
            "second",
            ["core-v2024.01.15", "app-v2024.02.03", "v2024.01.15"],
        ),
    ] {
        git_test_ok(dir, &["commit", "-q", "--allow-empty", "-m", message]);
        for tag in tags {
            git_test_ok(dir, &["tag", tag]);
        }
    }
    repo
}

/// [`scope_mode_ctx`] over [`padded_family_repo`]: the root scope is the
/// release of `core-v2024.01.15` per crate, `v2024.01.15` otherwise.
pub fn padded_mode_ctx(
    root: &std::path::Path,
    config: Config,
    options: crate::context::ContextOptions,
) -> crate::context::Context {
    mode_ctx(root, config, options, "core-v2024.01.15", "v2024.01.15")
}

/// The `(Version, normalized version)` `crate_name` releases under in
/// `mode` over [`padded_family_repo`]: `app` per crate is
/// `("2024.02.03", "2024.2.3")`, every other crate and mode
/// `("2024.01.15", "2024.1.15")`.
pub fn padded_mode_version(mode: &str, crate_name: &str) -> (&'static str, &'static str) {
    if mode == "per-crate" && crate_name == "app" {
        ("2024.02.03", "2024.2.3")
    } else {
        ("2024.01.15", "2024.1.15")
    }
}

fn mode_ctx(
    root: &std::path::Path,
    config: Config,
    options: crate::context::ContextOptions,
    separate_tag: &str,
    shared_tag: &str,
) -> crate::context::Context {
    let options = crate::context::ContextOptions {
        project_root: Some(root.to_path_buf()),
        ..options
    };
    let mut ctx = crate::context::Context::new(config, options);
    let project_name = ctx.config.project_name.clone();
    ctx.template_vars_mut().set("ProjectName", &project_name);
    let first = ctx.config.crate_universe()[0].clone();
    let tag = if crate::crate_scope::crates_tagged_separately(&ctx) {
        separate_tag
    } else {
        shared_tag
    };
    crate::release_tag::anchor_crate_tag(&mut ctx, &first, tag, super::test_logger());
    let families: Vec<String> = ctx
        .config
        .crate_universe()
        .iter()
        .map(|c| c.tag_family_template())
        .collect();
    for family in &families {
        let siblings: Vec<String> = families.iter().filter(|f| *f != family).cloned().collect();
        if let Ok(Some(tag)) =
            crate::git::find_family_tag_at_head_in(root, family, None, None, None, &siblings)
        {
            ctx.head_family_tags.insert(family.clone(), tag);
        }
    }
    ctx
}

/// The version `crate_name` renders under in `mode`: `app` is `2.0.0` per
/// crate, every other crate and mode `1.0.0`.
pub fn scope_mode_version(mode: &str, crate_name: &str) -> &'static str {
    if mode == "per-crate" && crate_name == "app" {
        "2.0.0"
    } else {
        "1.0.0"
    }
}

/// `config` with each top-level crate moved into a workspace of its own,
/// named after the crate, and `skip` as the `skip:` list of the workspace
/// holding `skipped_crate`: in [`SCOPE_MODES`]'s lockstep mode two
/// workspaces share one tag, per crate each workspace tags its own.
pub fn in_workspaces(mut config: Config, skipped_crate: &str, skip: &[&str]) -> Config {
    let crates = std::mem::take(&mut config.crates);
    config.workspaces = Some(
        crates
            .into_iter()
            .map(|c| crate::config::WorkspaceConfig {
                name: c.name.clone(),
                skip: if c.name == skipped_crate {
                    skip.iter().map(|s| s.to_string()).collect()
                } else {
                    Vec::new()
                },
                crates: vec![c],
                ..Default::default()
            })
            .collect(),
    );
    config
}

/// A repository whose first commit carries `app-v2.0.0` and whose HEAD
/// carries `core-v1.0.0` and `v1.0.0`: a per-crate push that tagged `core`
/// alone, so a run with no `--crate` releases `core` only.
pub fn one_tagged_crate_repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().expect("tempdir");
    let dir = repo.path();
    git_test_ok(dir, &["init", "-q"]);
    for (message, tags) in [
        ("first", &["app-v2.0.0"][..]),
        ("second", &["core-v1.0.0", "v1.0.0"][..]),
    ] {
        git_test_ok(dir, &["commit", "-q", "--allow-empty", "-m", message]);
        for tag in tags {
            git_test_ok(dir, &["tag", tag]);
        }
    }
    repo
}
