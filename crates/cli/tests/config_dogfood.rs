//! Dogfood guard: anodizer's own `.anodizer.yaml` omits every per-crate
//! `depends_on` and relies on derivation from each crate's `Cargo.toml` to
//! order the cargo publish. This test proves that derivation yields a valid,
//! acyclic, dependency-first publish order for the real workspace — the exact
//! property whose absence (a hand-listed `depends_on` missing the
//! `anodizer -> anodizer-stage-install-script` edge) can time out the
//! workspace-dep wait gate and fail a release.
#![cfg_attr(
    test,
    allow(
        clippy::disallowed_methods,
        reason = "a test runs processes directly; clippy.toml holds only production spawns to the recorded helpers"
    )
)]

use std::path::PathBuf;

use anodizer_core::config::Config;
use anodizer_core::util::topological_sort;

fn repo_root() -> PathBuf {
    // CARGO_MANIFEST_DIR is crates/cli; the workspace root is two levels up.
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .expect("resolve workspace root")
}

fn load_derived_config() -> (Config, PathBuf) {
    let root = repo_root();
    let yaml = std::fs::read_to_string(root.join(".anodizer.yaml")).expect("read .anodizer.yaml");
    let mut config: Config = serde_yaml_ng::from_str(&yaml).expect("parse .anodizer.yaml");
    // Derivation reads each crate's Cargo.toml relative to the base dir, so it
    // must be the workspace root (not the test's crates/cli working directory).
    config.populate_derived_depends_on(&root);
    (config, root)
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let out = anodizer_core::test_helpers::output_with_spawn_retry(
        || {
            let mut cmd = std::process::Command::new("git");
            cmd.current_dir(dir).args(args);
            cmd
        },
        "git",
    );
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// anodizer's own release block names `origin` in both spellings its clones
/// use, so a run over this repository prints no fallback line and, with the
/// remote listable, no unlistable-remote line.
#[test]
fn own_config_names_origin_as_the_release_remote_with_no_warning() {
    let (config, _root) = load_derived_config();
    for url in [
        "https://github.com/tj-smith47/anodizer",
        "git@github.com:tj-smith47/anodizer.git",
    ] {
        let work = tempfile::TempDir::new().unwrap();
        let bare = tempfile::TempDir::new().unwrap();
        git(bare.path(), &["init", "--bare", "-q"]);
        let dir = work.path();
        git(dir, &["init", "-q"]);
        git(dir, &["remote", "add", "origin", url]);
        let key = format!("url.{}.insteadOf", bare.path().display());
        git(dir, &["config", &key, url]);
        let choice = anodizer_core::git::release_remote_choice_in(dir, &config);
        assert_eq!(choice.name, "origin", "{url}");
        assert_eq!(choice.fallback_warning(), None, "{url}");
        let listing = anodizer_core::git::RemoteTags::read(dir, &choice.name);
        assert_eq!(listing.unreadable_warning(), None, "{url}");
    }
}

#[test]
fn own_config_lists_no_explicit_depends_on() {
    let root = repo_root();
    let yaml = std::fs::read_to_string(root.join(".anodizer.yaml")).unwrap();
    let raw: Config = serde_yaml_ng::from_str(&yaml).unwrap();
    let hand_listed: Vec<&str> = raw
        .crates
        .iter()
        .filter(|c| c.depends_on.is_some())
        .map(|c| c.name.as_str())
        .collect();
    assert!(
        hand_listed.is_empty(),
        "`.anodizer.yaml` must not hand-list `depends_on` (derivation owns the \
         publish order; a hand list drifts and silently breaks it) — found on: {hand_listed:?}"
    );
}

#[test]
fn derived_depends_on_yields_valid_publish_order() {
    let (config, _root) = load_derived_config();

    let graph: Vec<(String, Vec<String>)> = config
        .crates
        .iter()
        .map(|c| (c.name.clone(), c.depends_on.clone().unwrap_or_default()))
        .collect();
    assert!(!graph.is_empty(), "config has no crates");

    let names: std::collections::HashSet<&str> = graph.iter().map(|(n, _)| n.as_str()).collect();

    let order = topological_sort(&graph);
    assert_eq!(
        order.len(),
        graph.len(),
        "topological_sort dropped or duplicated crates (cycle?): {order:?}"
    );

    let position: std::collections::HashMap<&str, usize> = order
        .iter()
        .enumerate()
        .map(|(i, n)| (n.as_str(), i))
        .collect();

    // Every intra-workspace dependency must publish before the crate that
    // needs it — the invariant the cargo publisher's topological_sort exists
    // to guarantee, checked here against anodizer's real derived graph.
    for (name, deps) in &graph {
        let here = position[name.as_str()];
        for dep in deps {
            if !names.contains(dep.as_str()) {
                continue; // external dep, not part of the workspace publish set
            }
            assert!(
                position[dep.as_str()] < here,
                "publish order violates dependency: '{dep}' must come before '{name}' \
                 (dep at {}, crate at {here})",
                position[dep.as_str()]
            );
        }
    }
}

#[test]
fn derivation_recovers_the_install_script_edge_the_hand_list_missed() {
    let (config, _root) = load_derived_config();

    let anodizer = config
        .crates
        .iter()
        .find(|c| c.name == "anodizer")
        .expect("`anodizer` CLI crate present");
    let deps = anodizer
        .depends_on
        .as_ref()
        .expect("derivation populated `anodizer` depends_on");
    assert!(
        deps.iter().any(|d| d == "anodizer-stage-install-script"),
        "derivation must find the `anodizer -> anodizer-stage-install-script` \
         edge (the v0.19.0 hand-list omission), got: {deps:?}"
    );
}

#[test]
fn derivation_captures_versioned_dev_dependency_publish_order_edges() {
    let (config, _root) = load_derived_config();

    // `anodizer-stage-attest` depends on `anodizer-stage-checksum` ONLY through
    // `[dev-dependencies]` (a `workspace = true` dev-dep). `cargo publish`
    // resolves that versioned dev-dep, so checksum must publish first — the
    // exact edge whose omission stranded the v0.22.1 backfill (attest published
    // before checksum and hard-failed "failed to select a version for
    // anodizer-stage-checksum ^0.22.1"). Derivation must capture it.
    let attest = config
        .crates
        .iter()
        .find(|c| c.name == "anodizer-stage-attest")
        .expect("`anodizer-stage-attest` crate present");
    let deps = attest
        .depends_on
        .as_ref()
        .expect("derivation populated `anodizer-stage-attest` depends_on");
    assert!(
        deps.iter().any(|d| d == "anodizer-stage-checksum"),
        "derivation must capture the dev-dependency publish-order edge \
         `anodizer-stage-attest -> anodizer-stage-checksum`, got: {deps:?}"
    );

    // A crate must never depend on itself: crates carry a `path`/`workspace`
    // dev-dependency on their own package for the `test-helpers` feature, which
    // must not leak into the publish-order graph as a self-edge.
    for c in &config.crates {
        if let Some(deps) = &c.depends_on {
            assert!(
                !deps.contains(&c.name),
                "crate '{}' has a self-edge in its derived depends_on: {deps:?}",
                c.name
            );
        }
    }
}
