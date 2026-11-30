//! The version each publisher writes for a tag whose text differs from its
//! normalized version (`v2024.01.15`, normalized `2024.1.15`): a registry
//! that keeps the version string as given carries the tag text, and one
//! that normalizes it (NuGet, krew's semver check) carries the normalized
//! form, while every download URL keeps the tag text.

use std::collections::HashMap;

use anodizer_core::artifact::{Artifact, ArtifactKind};
use anodizer_core::config::{
    AurConfig, ChocolateyConfig, CrateConfig, GitHubConfig, HomebrewConfig, KrewConfig, NixConfig,
    PublishConfig, ReleaseConfig, RepositoryConfig, ScoopConfig, WingetConfig,
};
use anodizer_core::context::Context;
use anodizer_core::crate_scope::own_crate_scope;
use anodizer_core::test_helpers::scripted_responder::{ScriptedRoute, spawn_scripted_responder};
use anodizer_core::test_helpers::tag_families::{
    SCOPE_MODES, padded_family_repo, padded_mode_ctx, padded_mode_version, scope_mode_config,
};
use anodizer_core::test_helpers::test_logger;

fn repo(name: &str) -> Option<RepositoryConfig> {
    Some(RepositoryConfig {
        owner: Some("o".to_string()),
        name: Some(name.to_string()),
        branch: Some("main".to_string()),
        ..Default::default()
    })
}

fn publishers(c: &mut CrateConfig) {
    let n = c.name.clone();
    let desc = Some(format!("{n} tool"));
    let home = Some(format!("https://example.com/{n}"));
    let license = Some("MIT".to_string());
    c.release = Some(ReleaseConfig {
        github: Some(GitHubConfig {
            owner: "o".to_string(),
            name: "demo".to_string(),
            token: None,
        }),
        ..Default::default()
    });
    c.publish = Some(PublishConfig {
        homebrew: Some(HomebrewConfig {
            name: Some(n.clone()),
            repository: repo("homebrew-tap"),
            description: desc.clone(),
            homepage: home.clone(),
            license: license.clone(),
            ..Default::default()
        }),
        scoop: Some(ScoopConfig {
            name: Some(n.clone()),
            repository: repo("scoop-bucket"),
            description: desc.clone(),
            homepage: home.clone(),
            license: license.clone(),
            ..Default::default()
        }),
        winget: Some(WingetConfig {
            name: Some(n.clone()),
            package_name: Some(n.clone()),
            package_identifier: Some(format!("Acme.{n}")),
            publisher: Some("Acme".to_string()),
            publisher_url: home.clone(),
            license: license.clone(),
            short_description: desc.clone(),
            homepage: home.clone(),
            repository: repo("winget-pkgs"),
            ..Default::default()
        }),
        aur: Some(AurConfig {
            name: Some(format!("{n}-bin")),
            description: desc.clone(),
            homepage: home.clone(),
            license: license.clone(),
            maintainers: Some(vec!["Acme <dev@example.com>".to_string()]),
            git_url: Some(format!("ssh://aur@aur.archlinux.org/{n}-bin.git")),
            ..Default::default()
        }),
        nix: Some(NixConfig {
            name: Some(n.clone()),
            repository: repo("nur"),
            description: desc.clone(),
            homepage: home.clone(),
            license: license.clone(),
            main_program: Some(n.clone()),
            ..Default::default()
        }),
        chocolatey: Some(ChocolateyConfig {
            name: Some(n.clone()),
            repository: repo("demo"),
            authors: Some("Acme".to_string()),
            project_url: home.clone(),
            description: desc.clone(),
            license: Some("https://example.com/license".to_string()),
            ..Default::default()
        }),
        krew: Some(KrewConfig {
            name: Some(n.clone()),
            repository: repo("krew-index"),
            description: desc.clone(),
            short_description: desc.clone(),
            homepage: home.clone(),
            ..Default::default()
        }),
        ..Default::default()
    });
}

/// The archives `crate_name` released under `tag`, each with the URL of its
/// asset on that tag's release.
fn add_archives(ctx: &mut Context, crate_name: &str, tag: &str) {
    for (target, os, arch, format) in [
        ("x86_64-unknown-linux-gnu", "linux", "amd64", "tar.gz"),
        ("x86_64-apple-darwin", "darwin", "amd64", "tar.gz"),
        ("x86_64-pc-windows-msvc", "windows", "amd64", "zip"),
    ] {
        let name = format!("{crate_name}-{target}.{format}");
        let mut meta = HashMap::new();
        meta.insert(
            "url".to_string(),
            format!("https://github.com/o/demo/releases/download/{tag}/{name}"),
        );
        meta.insert("sha256".to_string(), "a".repeat(64));
        meta.insert("format".to_string(), format.to_string());
        meta.insert("os".to_string(), os.to_string());
        meta.insert("arch".to_string(), arch.to_string());
        meta.insert("extra_binaries".to_string(), crate_name.to_string());
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Archive,
            path: std::path::PathBuf::from(format!("/dist/{name}")),
            name,
            target: Some(target.to_string()),
            crate_name: crate_name.to_string(),
            metadata: meta,
            size: None,
        });
    }
}

fn has_line(body: &str, line: &str) -> bool {
    body.lines().any(|l| l.trim() == line)
}

#[test]
fn each_registry_carries_its_own_version_form_for_a_zero_padded_tag_in_every_config_mode() {
    let repo = padded_family_repo();
    let log = test_logger();
    for mode in SCOPE_MODES {
        let config = scope_mode_config(mode, publishers);
        let names: Vec<String> = config.crates.iter().map(|c| c.name.clone()).collect();
        let mut ctx = padded_mode_ctx(repo.path(), config, Default::default());
        for name in &names {
            let (text, normalized) = padded_mode_version(mode, name);
            let tag = if mode == "per-crate" {
                format!("{name}-v{text}")
            } else {
                format!("v{text}")
            };
            add_archives(&mut ctx, name, &tag);
            let at = format!("{mode}/{name}");
            let url = format!("https://github.com/o/demo/releases/download/{tag}/");
            let scope = own_crate_scope(&mut ctx, name).unwrap();

            let formula = crate::homebrew::render_homebrew_formula_for_crate(&scope, name, log)
                .unwrap_or_else(|e| panic!("{at} homebrew: {e:#}"))
                .unwrap();
            assert!(
                has_line(&formula.formula, &format!("version \"{text}\"")),
                "{at} homebrew:\n{}",
                formula.formula
            );
            assert!(
                formula.formula.contains(&url),
                "{at} homebrew URL:\n{}",
                formula.formula
            );

            let scoop = crate::scoop::render_scoop_manifest_for_crate(&scope, name, log)
                .unwrap_or_else(|e| panic!("{at} scoop: {e:#}"))
                .unwrap();
            let scoop_json: serde_json::Value = serde_json::from_str(&scoop).unwrap();
            assert_eq!(scoop_json["version"], text, "{at} scoop:\n{scoop}");
            assert!(scoop.contains(&url), "{at} scoop URL:\n{scoop}");

            let winget = crate::winget::render_winget_manifests_for_crate(&scope, name, log)
                .unwrap_or_else(|e| panic!("{at} winget: {e:#}"))
                .unwrap();
            for body in [
                &winget.version_yaml,
                &winget.installer_yaml,
                &winget.locale_yaml,
            ] {
                assert!(
                    has_line(body, &format!("PackageVersion: {text}")),
                    "{at} winget:\n{body}"
                );
            }
            assert!(winget.installer_yaml.contains(&url), "{at} winget URL");

            let aur = crate::aur::render_aur_pkgbuild_and_srcinfo_for_crate(&scope, name, log)
                .unwrap_or_else(|e| panic!("{at} aur: {e:#}"))
                .unwrap();
            assert!(
                has_line(&aur.pkgbuild, &format!("pkgver={text}")),
                "{at} aur:\n{}",
                aur.pkgbuild
            );
            assert!(
                has_line(&aur.srcinfo, &format!("pkgver = {text}")),
                "{at} aur:\n{}",
                aur.srcinfo
            );
            assert!(aur.srcinfo.contains(&url), "{at} aur URL:\n{}", aur.srcinfo);

            let nix = crate::nix::render_nix_for_validation(&scope, name, log)
                .unwrap_or_else(|e| panic!("{at} nix: {e:#}"))
                .unwrap();
            assert!(
                nix.expr.contains(&format!("version = \"{text}\";")),
                "{at} nix:\n{}",
                nix.expr
            );
            assert!(nix.expr.contains(&url), "{at} nix URL:\n{}", nix.expr);

            let nuspec = crate::chocolatey::render_nuspec_for_crate(&scope, name, log)
                .unwrap_or_else(|e| panic!("{at} chocolatey: {e:#}"))
                .unwrap();
            assert!(
                nuspec.contains(&format!("<version>{normalized}</version>")),
                "{at} chocolatey:\n{nuspec}"
            );
            let choco =
                crate::chocolatey::publisher::collect_chocolatey_target(&scope, name).unwrap();
            assert_eq!(choco.version, normalized, "{at} chocolatey target");

            let krew = crate::krew::render_krew_manifest_for_crate(&scope, name, log)
                .unwrap_or_else(|e| panic!("{at} krew: {e:#}"))
                .unwrap();
            assert!(
                has_line(&krew, &format!("version: v{normalized}")),
                "{at} krew:\n{krew}"
            );
            assert!(krew.contains(&url), "{at} krew URL:\n{krew}");
            let krew_target = crate::krew::publisher::collect_krew_target(&scope, name, log)
                .unwrap()
                .unwrap();
            assert_eq!(
                krew_target.branch,
                format!("{name}-v{normalized}"),
                "{at} krew branch"
            );
            drop(scope);
        }
    }
}

fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

fn ok(body: &str) -> &'static str {
    leak(format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    ))
}

fn route(path: String, response: &'static str) -> ScriptedRoute {
    ScriptedRoute {
        method: "GET",
        path_pattern: leak(path),
        response,
        times: None,
    }
}

/// Each crate of `mode` with its released (normalized) version.
fn released(mode: &str) -> Vec<(&'static str, &'static str)> {
    let names: &[&'static str] = if mode == "single" {
        &["app"]
    } else {
        &["core", "app"]
    };
    names
        .iter()
        .map(|n| (*n, padded_mode_version(mode, n).1))
        .collect()
}

fn assert_complete(state: anodizer_core::ReconcileState, at: &str) {
    assert!(
        matches!(state, anodizer_core::ReconcileState::Complete { .. }),
        "{at}: {state:?}"
    );
}

/// npm's reconcile over `mode` in `npm_mode`, against a registry that
/// answers 200 on `landed` and 404 on every other path: the state and the
/// paths it asked for.
fn npm_reconcile(
    repo: &std::path::Path,
    mode: &str,
    npm_mode: anodizer_core::config::NpmMode,
    landed: &[String],
) -> (anodizer_core::ReconcileState, Vec<String>) {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use anodizer_core::Publisher as _;
    let routes = landed.iter().map(|p| route(p.clone(), ok("{}"))).collect();
    let (addr, requests) = spawn_scripted_responder(routes);
    let mut config = scope_mode_config(mode, |_| {});
    config.npms = Some(
        released(mode)
            .into_iter()
            .map(|(name, _)| anodizer_core::config::NpmConfig {
                name: Some(format!("@acme/pkg-{name}")),
                ids: Some(vec![name.to_string()]),
                registry: Some(format!("http://{addr}")),
                mode: npm_mode,
                scope: Some("@acme".to_string()),
                ..Default::default()
            })
            .collect(),
    );
    let mut ctx = padded_mode_ctx(repo, config, Default::default());
    for (name, _) in released(mode) {
        let (text, _) = padded_mode_version(mode, name);
        let tag = if mode == "per-crate" {
            format!("{name}-v{text}")
        } else {
            format!("v{text}")
        };
        add_archives(&mut ctx, name, &tag);
        ctx.artifacts.add(Artifact {
            kind: ArtifactKind::Binary,
            path: std::path::PathBuf::from(format!("/dist/{name}")),
            name: name.to_string(),
            target: Some("x86_64-unknown-linux-gnu".to_string()),
            crate_name: name.to_string(),
            metadata: [("binary".to_string(), name.to_string())].into(),
            size: None,
        });
    }
    let state = crate::npm::NpmPublisher::new().reconcile(&mut ctx).unwrap();
    let paths = requests
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.path.clone())
        .collect();
    (state, paths)
}

#[test]
fn an_npm_package_landed_at_the_normalized_version_reconciles_as_published_in_every_config_mode() {
    use anodizer_core::config::NpmMode;
    let repo = padded_family_repo();
    for mode in SCOPE_MODES {
        let postinstall: Vec<String> = released(mode)
            .into_iter()
            .map(|(name, v)| format!("/@acme%2Fpkg-{name}/{v}"))
            .collect();
        let (state, paths) = npm_reconcile(repo.path(), mode, NpmMode::Postinstall, &postinstall);
        assert_complete(state, &format!("{mode} npm postinstall {paths:?}"));

        // The optional-deps package names come from the layout, and the
        // probe stops at the first package missing, so each pass serves the
        // paths the last one asked for until none is missing.
        let mut landed: Vec<String> = Vec::new();
        let (state, paths) = loop {
            let (state, paths) = npm_reconcile(repo.path(), mode, NpmMode::OptionalDeps, &landed);
            let new: Vec<String> = paths
                .iter()
                .filter(|p| !landed.contains(p))
                .cloned()
                .collect();
            if new.is_empty() {
                break (state, paths);
            }
            landed.extend(new);
        };
        assert!(
            landed.len() >= 2,
            "{mode} npm optional-deps asked {landed:?}"
        );
        for path in &landed {
            assert!(
                released(mode)
                    .iter()
                    .any(|(_, v)| path.ends_with(&format!("/{v}"))),
                "{mode} npm optional-deps asked {path}"
            );
        }
        assert_complete(state, &format!("{mode} npm optional-deps {paths:?}"));
    }
}

#[test]
fn a_pypi_wheel_landed_at_the_normalized_version_reconciles_as_published_in_every_config_mode() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use anodizer_core::Publisher as _;
    let repo = padded_family_repo();
    let bins = tempfile::tempdir().unwrap();
    let target = "x86_64-unknown-linux-gnu";
    for mode in SCOPE_MODES {
        let routes = released(mode)
            .into_iter()
            .map(|(name, v)| {
                route(
                    format!("/simple/pkg-{name}/"),
                    ok(&format!(
                        "<a href=\"/files/pkg_{name}-{v}-py3-none-manylinux_2_17_x86_64.whl\">w</a>"
                    )),
                )
            })
            .collect();
        let (addr, requests) = spawn_scripted_responder(routes);
        let mut config = scope_mode_config(mode, |_| {});
        config.pypis = Some(
            released(mode)
                .into_iter()
                .map(|(name, _)| anodizer_core::config::PypiConfig {
                    name: Some(format!("pkg-{name}")),
                    ids: Some(vec![name.to_string()]),
                    index_url: Some(format!("http://{addr}/legacy/")),
                    platform_tag_overrides: Some(
                        [(target.to_string(), "manylinux_2_17_x86_64".to_string())].into(),
                    ),
                    ..Default::default()
                })
                .collect(),
        );
        let mut ctx = padded_mode_ctx(repo.path(), config, Default::default());
        for (name, _) in released(mode) {
            let path = bins.path().join(name);
            std::fs::write(&path, b"not an object file").unwrap();
            ctx.artifacts.add(Artifact {
                kind: ArtifactKind::Binary,
                path,
                name: name.to_string(),
                target: Some(target.to_string()),
                crate_name: name.to_string(),
                metadata: HashMap::new(),
                size: None,
            });
        }
        let state = crate::pypi::PypiPublisher::new()
            .reconcile(&mut ctx)
            .unwrap();
        let paths: Vec<String> = requests
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.path.clone())
            .collect();
        assert_complete(state, &format!("{mode} pypi {paths:?}"));
    }
}

#[test]
fn a_chocolatey_package_queued_at_the_normalized_version_reconciles_as_submitted_in_every_config_mode()
 {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    use anodizer_core::Publisher as _;
    let repo = padded_family_repo();
    for mode in SCOPE_MODES {
        let routes = released(mode)
            .into_iter()
            .map(|(name, v)| {
                let id = format!("Packages(Id='{name}',Version='{v}')");
                route(
                    format!("/api/v2/{id}"),
                    ok(&format!(
                        "<entry><id>http://feed/api/v2/{id}</id><m:properties>\
                         <d:PackageHash>abc==</d:PackageHash>\
                         <d:PackageHashAlgorithm>SHA512</d:PackageHashAlgorithm>\
                         <d:PackageStatus>Submitted</d:PackageStatus>\
                         </m:properties></entry>"
                    )),
                )
            })
            .collect();
        let (addr, requests) = spawn_scripted_responder(routes);
        let config = scope_mode_config(mode, |c| {
            c.publish = Some(PublishConfig {
                chocolatey: Some(ChocolateyConfig {
                    source_repo: Some(format!("http://{addr}/")),
                    ..Default::default()
                }),
                ..Default::default()
            });
        });
        let mut ctx = padded_mode_ctx(repo.path(), config, Default::default());
        let state = crate::chocolatey::publisher::ChocolateyPublisher::new()
            .reconcile(&mut ctx)
            .unwrap();
        let paths: Vec<String> = requests
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.path.clone())
            .collect();
        assert_complete(state, &format!("{mode} chocolatey {paths:?}"));
    }
}

#[test]
fn a_crate_landed_at_the_normalized_version_is_found_and_linked_in_every_config_mode() {
    let _offline = anodizer_core::test_helpers::network_guard::offline_process_locked();
    let repo = padded_family_repo();
    let log = test_logger();
    for mode in SCOPE_MODES {
        let work = tempfile::tempdir().unwrap();
        let config = scope_mode_config(mode, |c| {
            let (_, normalized) = padded_mode_version(mode, &c.name);
            let dir = work.path().join(&c.name);
            std::fs::create_dir_all(dir.join("src")).unwrap();
            std::fs::write(dir.join("src/lib.rs"), "").unwrap();
            std::fs::write(
                dir.join("Cargo.toml"),
                format!(
                    "[package]\nname = \"{}\"\nversion = \"{normalized}\"\nedition = \"2024\"\n",
                    c.name
                ),
            )
            .unwrap();
            c.path = dir.to_string_lossy().into_owned();
            c.publish = Some(PublishConfig {
                cargo: Some(anodizer_core::config::CargoPublishConfig::default()),
                ..Default::default()
            });
        });
        let mut ctx = padded_mode_ctx(repo.path(), config, Default::default());
        let plan = crate::cargo::cargo_publish_plan(&mut ctx, &[], log).unwrap();
        for (name, normalized) in released(mode) {
            let at = format!("{mode}/{name}");
            let version = plan.versions.get(name).cloned().unwrap_or_default();
            assert_eq!(version, normalized, "{at} plan version");
            let (addr, _) = spawn_scripted_responder(vec![route(
                format!("/{name}"),
                ok(&format!(
                    "{{\"name\":\"{name}\",\"vers\":\"{normalized}\",\"cksum\":\"{}\"}}\n",
                    "b".repeat(64)
                )),
            )]);
            let found = crate::cargo::is_already_published_at(
                &format!("http://{addr}/{name}"),
                name,
                &version,
                &anodizer_core::retry::RetryPolicy::PREFLIGHT,
                None,
                log,
            )
            .unwrap();
            assert_eq!(found, Some("b".repeat(64)), "{at} index probe");
        }
        let first = crate::cargo::first_published_crate(&ctx).unwrap();
        assert_eq!(
            first.version,
            padded_mode_version(mode, &first.name).1,
            "{mode} crates.io link"
        );
    }
}

/// The version form each page states, one statement per form, each
/// example checked against the function that makes the form.
fn version_form_lines() -> HashMap<&'static str, &'static str> {
    use anodizer_core::git::normalized_version;
    let text =
        "**Version form:** the tag's version as written: a tag `v2024.01.15` sends `2024.01.15`.";
    assert_eq!(normalized_version("2024.01.15"), "2024.1.15");
    assert_eq!(normalized_version("1.2"), "1.2.0");
    let normalized = "**Version form:** the normalized version: a tag `v2024.01.15` sends `2024.1.15`, and `v1.2` sends `1.2.0`.";
    assert_eq!(
        crate::pypi::pep::semver_to_pep440("2024.01.15").unwrap(),
        "2024.1.15"
    );
    assert_eq!(
        crate::pypi::pep::semver_to_pep440("1.3.0-rc.1").unwrap(),
        "1.3.0rc1"
    );
    let pep440 = "**Version form:** PEP 440: a tag `v2024.01.15` sends `2024.1.15`, and `v1.3.0-rc.1` sends `1.3.0rc1`.";
    let krew =
        "**Version form:** `v` and the normalized version: a tag `v2024.01.15` sends `v2024.1.15`.";
    assert_eq!(crate::aur::aur_pkgver("2024.01.15"), "2024.01.15");
    assert_eq!(crate::aur::aur_pkgver("1.3.0-rc.1"), "1.3.0_rc.1");
    for (file, source) in [
        ("aur/resolve.rs", include_str!("aur/resolve.rs")),
        ("aur/publish.rs", include_str!("aur/publish.rs")),
        (
            "aur_source/publish.rs",
            include_str!("aur_source/publish.rs"),
        ),
        ("aur_source/render.rs", include_str!("aur_source/render.rs")),
    ] {
        assert!(
            source.contains("aur_pkgver(") && !source.contains(".replace('-', \"_\")"),
            "{file} writes the AUR pkgver through aur_pkgver"
        );
    }
    let aur = "**Version form:** the tag's version as written, with each `-` written as `_`, which pacman refuses in a `pkgver`: a tag `v2024.01.15` sends `2024.01.15`, and `v1.3.0-rc.1` sends `1.3.0_rc.1`.";
    let none = "**Version form:** none: this publisher sends no version to the registry.";
    let nfpm = "**Version form:** the parsed version nfpm writes: a tag `v2024.01.15` packages as `2024.1.15`.";
    HashMap::from([
        ("text", text),
        ("normalized", normalized),
        ("pep440", pep440),
        ("krew", krew),
        ("aur", aur),
        ("none", none),
        ("nfpm", nfpm),
        (
            "binstall",
            "**Version form (cargo-binstall `pkg-url`):** the `{ version }` token when the tag's version is already normalized, else the literal URL of the release's asset: a tag `v2024.01.15` writes the URL holding `2024.01.15`.",
        ),
    ])
}

/// Each page that writes a version to a registry, with the forms it
/// states, in page order. `.claude/rules/registry-version-form.md` keeps
/// the same table with the test that holds each form in code.
const PAGE_FORMS: &[(&str, &[&str])] = &[
    ("publish/artifactory.md", &["text"]),
    ("publish/aur-sources.md", &["aur"]),
    ("publish/aur.md", &["aur"]),
    ("publish/blob-storage.md", &["text"]),
    ("publish/chocolatey.md", &["normalized"]),
    ("publish/cloudsmith.md", &["normalized"]),
    ("publish/crates-io.md", &["normalized", "binstall"]),
    ("publish/custom-publishers.md", &["text"]),
    ("publish/dockerhub.md", &["none"]),
    ("publish/gemfury.md", &["normalized"]),
    ("publish/github.md", &["text"]),
    ("publish/homebrew-casks.md", &["text"]),
    ("publish/homebrew-core.md", &["text"]),
    ("publish/homebrew.md", &["text"]),
    ("publish/iru.md", &["none"]),
    ("publish/krew.md", &["krew"]),
    ("publish/mcp-registry.md", &["text"]),
    ("publish/nix.md", &["text"]),
    ("publish/npm.md", &["normalized"]),
    ("publish/pypi.md", &["pep440"]),
    ("publish/schemastore.md", &["text"]),
    ("publish/scm/gitea.md", &["text"]),
    ("publish/scm/gitlab.md", &["text"]),
    ("publish/scoop.md", &["text"]),
    ("publish/upload.md", &["text"]),
    ("publish/winget.md", &["text"]),
    ("packages/docker-manifests.md", &["text"]),
    ("packages/docker.md", &["text"]),
    ("packages/nfpm.md", &["nfpm"]),
    ("packages/podman.md", &["text"]),
    ("packages/snapcraft.md", &["text"]),
];

/// The pages under `publish/` that describe no publisher of their own.
const NOT_A_PUBLISHER_PAGE: &[&str] = &[
    "publish/_index.md",
    "publish/before-publish.md",
    "publish/milestones.md",
    "publish/nightlies.md",
    "publish/promote.md",
    "publish/scm/_index.md",
    "publish/selecting-publishers.md",
    "publish/snapshots.md",
    "publish/validation.md",
];

#[test]
fn every_publisher_page_states_the_version_form_it_sends() {
    use anodizer_core::test_helpers::docs_pages::{docs_pages, read_docs_page};
    let forms = version_form_lines();
    for (page, expected) in PAGE_FORMS {
        let body = read_docs_page(page);
        let stated: Vec<&str> = body
            .lines()
            .filter(|l| l.starts_with("**Version form"))
            .collect();
        let want: Vec<&str> = expected.iter().map(|f| forms[f]).collect();
        assert_eq!(stated, want, "{page}: its version form statements");
    }
    let listed: Vec<&str> = PAGE_FORMS.iter().map(|(p, _)| *p).collect();
    for page in docs_pages() {
        let page = page.to_string_lossy().into_owned();
        let body = read_docs_page(&page);
        let states = body.lines().any(|l| l.starts_with("**Version form"));
        let publisher_page =
            page.starts_with("publish/") && !NOT_A_PUBLISHER_PAGE.contains(&page.as_str());
        assert!(
            listed.contains(&page.as_str()) || !(states || publisher_page),
            "{page} is a publisher page or states a version form, and is not in PAGE_FORMS"
        );
    }
}
