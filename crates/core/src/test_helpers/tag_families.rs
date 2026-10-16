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
