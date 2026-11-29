//! A crate whose Cargo.toml sets `documentation` and no `homepage` gets its
//! documentation URL as the homepage of every manifest that carries one, in
//! single-crate, lockstep and per-crate configs.

use std::collections::HashMap;

use anodizer_core::artifact::{Artifact, ArtifactKind};
use anodizer_core::config::{
    AurConfig, ChocolateyConfig, CrateConfig, GitHubConfig, HomebrewConfig, KrewConfig, NixConfig,
    PublishConfig, PypiConfig, ReleaseConfig, RepositoryConfig, ScoopConfig, WingetConfig,
};
use anodizer_core::context::Context;
use anodizer_core::crate_scope::own_crate_scope;
use anodizer_core::test_helpers::tag_families::{
    SCOPE_MODES, scope_mode_config, scope_mode_ctx, scope_mode_version, two_family_repo,
};
use anodizer_core::test_helpers::test_logger;

const DOCS: &str = "https://docs.example/demo";
const REPOSITORY: &str = "https://code.example/demo";

fn repo(name: &str) -> Option<RepositoryConfig> {
    Some(RepositoryConfig {
        owner: Some("o".to_string()),
        name: Some(name.to_string()),
        branch: Some("main".to_string()),
        ..Default::default()
    })
}

/// Every publisher that writes a homepage, none of them given one, so each
/// falls back to the crate's derived metadata.
fn publishers(c: &mut CrateConfig) {
    let n = c.name.clone();
    let desc = Some(format!("{n} tool"));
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
            license: license.clone(),
            ..Default::default()
        }),
        scoop: Some(ScoopConfig {
            name: Some(n.clone()),
            repository: repo("scoop-bucket"),
            description: desc.clone(),
            license: license.clone(),
            ..Default::default()
        }),
        winget: Some(WingetConfig {
            name: Some(n.clone()),
            package_name: Some(n.clone()),
            package_identifier: Some(format!("Acme.{n}")),
            publisher: Some("Acme".to_string()),
            license: license.clone(),
            short_description: desc.clone(),
            repository: repo("winget-pkgs"),
            ..Default::default()
        }),
        aur: Some(AurConfig {
            name: Some(format!("{n}-bin")),
            description: desc.clone(),
            license: license.clone(),
            maintainers: Some(vec!["Acme <dev@example.com>".to_string()]),
            git_url: Some(format!("ssh://aur@aur.archlinux.org/{n}-bin.git")),
            ..Default::default()
        }),
        nix: Some(NixConfig {
            name: Some(n.clone()),
            repository: repo("nur"),
            description: desc.clone(),
            license: license.clone(),
            main_program: Some(n.clone()),
            ..Default::default()
        }),
        chocolatey: Some(ChocolateyConfig {
            name: Some(n.clone()),
            repository: repo("demo"),
            authors: Some("Acme".to_string()),
            description: desc.clone(),
            license: Some("https://example.com/license".to_string()),
            ..Default::default()
        }),
        krew: Some(KrewConfig {
            name: Some(n.clone()),
            repository: repo("krew-index"),
            description: desc.clone(),
            short_description: desc.clone(),
            ..Default::default()
        }),
        ..Default::default()
    });
}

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
fn a_documentation_url_is_the_homepage_of_every_manifest_in_every_config_mode() {
    let repo = two_family_repo();
    anodizer_core::test_helpers::cargo_fixture::write_manifest(
        &repo.path().join("Cargo.toml"),
        &format!(
            "[package]\nname = \"demo\"\nversion = \"1.0.0\"\n\
             documentation = \"{DOCS}\"\nrepository = \"{REPOSITORY}\"\n"
        ),
    );
    let log = test_logger();
    for mode in SCOPE_MODES {
        let mut config = scope_mode_config(mode, publishers);
        config.populate_derived_metadata(repo.path());
        let names: Vec<String> = config.crates.iter().map(|c| c.name.clone()).collect();
        let mut ctx = scope_mode_ctx(repo.path(), config, Default::default());
        for name in &names {
            let version = scope_mode_version(mode, name);
            let tag = if mode == "per-crate" {
                format!("{name}-v{version}")
            } else {
                format!("v{version}")
            };
            add_archives(&mut ctx, name, &tag);
            let at = format!("{mode}/{name}");
            let scope = own_crate_scope(&mut ctx, name).unwrap();

            let formula = crate::homebrew::render_homebrew_formula_for_crate(&scope, name, log)
                .unwrap_or_else(|e| panic!("{at} homebrew: {e:#}"))
                .unwrap();
            assert!(
                has_line(&formula.formula, &format!("homepage \"{DOCS}\"")),
                "{at} homebrew:\n{}",
                formula.formula
            );

            let scoop = crate::scoop::render_scoop_manifest_for_crate(&scope, name, log)
                .unwrap_or_else(|e| panic!("{at} scoop: {e:#}"))
                .unwrap();
            let scoop_json: serde_json::Value = serde_json::from_str(&scoop).unwrap();
            assert_eq!(scoop_json["homepage"], DOCS, "{at} scoop:\n{scoop}");

            let winget = crate::winget::render_winget_manifests_for_crate(&scope, name, log)
                .unwrap_or_else(|e| panic!("{at} winget: {e:#}"))
                .unwrap();
            assert!(
                has_line(&winget.locale_yaml, &format!("PackageUrl: {DOCS}")),
                "{at} winget:\n{}",
                winget.locale_yaml
            );

            let aur = crate::aur::render_aur_pkgbuild_and_srcinfo_for_crate(&scope, name, log)
                .unwrap_or_else(|e| panic!("{at} aur: {e:#}"))
                .unwrap();
            assert!(
                has_line(&aur.srcinfo, &format!("url = {DOCS}")),
                "{at} aur:\n{}",
                aur.srcinfo
            );

            let nix = crate::nix::render_nix_for_validation(&scope, name, log)
                .unwrap_or_else(|e| panic!("{at} nix: {e:#}"))
                .unwrap();
            assert!(
                nix.expr.contains(&format!("homepage = \"{DOCS}\";")),
                "{at} nix:\n{}",
                nix.expr
            );

            let nuspec = crate::chocolatey::render_nuspec_for_crate(&scope, name, log)
                .unwrap_or_else(|e| panic!("{at} chocolatey: {e:#}"))
                .unwrap();
            assert!(
                nuspec.contains("<projectUrl>https://github.com/o/demo</projectUrl>"),
                "{at} chocolatey keeps the repository page:\n{nuspec}"
            );

            let krew = crate::krew::render_krew_manifest_for_crate(&scope, name, log)
                .unwrap_or_else(|e| panic!("{at} krew: {e:#}"))
                .unwrap();
            assert!(
                has_line(&krew, &format!("homepage: {DOCS}")),
                "{at} krew:\n{krew}"
            );

            let wheel = crate::pypi::publisher::build_spec_base(
                &scope,
                &PypiConfig::default(),
                name,
                version,
                name,
            )
            .unwrap_or_else(|e| panic!("{at} pypi: {e:#}"));
            assert_eq!(wheel.homepage.as_deref(), Some(DOCS), "{at} pypi");
            drop(scope);
        }
    }
}

fn chocolatey_project_url(
    mode: &str,
    cargo_toml: &str,
    metadata_homepage: Option<&str>,
    project_url: Option<&str>,
    github_api: Option<&str>,
) -> Vec<String> {
    let repo = two_family_repo();
    anodizer_core::test_helpers::cargo_fixture::write_manifest(
        &repo.path().join("Cargo.toml"),
        cargo_toml,
    );
    let log = test_logger();
    let mut config = scope_mode_config(mode, |c| {
        publishers(c);
        if let Some(choco) = c.publish.as_mut().and_then(|p| p.chocolatey.as_mut()) {
            choco.project_url = project_url.map(str::to_string);
        }
    });
    if let Some(home) = metadata_homepage {
        config.metadata = Some(anodizer_core::config::MetadataConfig {
            homepage: Some(home.to_string()),
            ..Default::default()
        });
    }
    config.github_urls = github_api.map(|api| anodizer_core::config::GitHubUrlsConfig {
        api: Some(api.to_string()),
        ..Default::default()
    });
    config.populate_derived_metadata(repo.path());
    let names: Vec<String> = config.crates.iter().map(|c| c.name.clone()).collect();
    let mut ctx = scope_mode_ctx(repo.path(), config, Default::default());
    let mut urls = Vec::new();
    for name in &names {
        let version = scope_mode_version(mode, name);
        let tag = if mode == "per-crate" {
            format!("{name}-v{version}")
        } else {
            format!("v{version}")
        };
        add_archives(&mut ctx, name, &tag);
        let scope = own_crate_scope(&mut ctx, name).unwrap();
        let nuspec = crate::chocolatey::render_nuspec_for_crate(&scope, name, log)
            .unwrap_or_else(|e| panic!("{mode}/{name} chocolatey: {e:#}"))
            .unwrap();
        let url = nuspec
            .split("<projectUrl>")
            .nth(1)
            .and_then(|rest| rest.split("</projectUrl>").next())
            .unwrap_or_else(|| panic!("{mode}/{name}: no projectUrl in\n{nuspec}"))
            .to_string();
        urls.push(url);
        drop(scope);
    }
    urls
}

#[test]
fn the_chocolatey_project_url_reads_project_url_then_the_repository_page_in_every_config_mode() {
    let with_urls = format!(
        "[package]\nname = \"demo\"\nversion = \"1.0.0\"\nhomepage = \"https://cargo.example/\"\n\
         documentation = \"{DOCS}\"\nrepository = \"{REPOSITORY}\"\n"
    );
    let bare = "[package]\nname = \"demo\"\nversion = \"1.0.0\"\n";
    for mode in SCOPE_MODES {
        for url in chocolatey_project_url(
            mode,
            &with_urls,
            Some("https://home.example/"),
            Some("https://choco.example/"),
            None,
        ) {
            assert_eq!(url, "https://choco.example/", "{mode}: project_url wins");
        }
        // A homepage from metadata or Cargo.toml does not reach <projectUrl>,
        // so the bytes v0.30.0 pushed for an approved version stay the same.
        for url in
            chocolatey_project_url(mode, &with_urls, Some("https://home.example/"), None, None)
        {
            assert_eq!(
                url, "https://github.com/o/demo",
                "{mode}: the homepage is not read"
            );
        }
        for url in chocolatey_project_url(mode, bare, None, None, None) {
            assert_eq!(
                url, "https://github.com/o/demo",
                "{mode}: the repository page"
            );
        }
        for url in chocolatey_project_url(
            mode,
            bare,
            None,
            None,
            Some("https://ghe.example.com/api/v3"),
        ) {
            assert_eq!(
                url, "https://ghe.example.com/o/demo",
                "{mode}: the repository page on the github_urls host"
            );
        }
    }
}
