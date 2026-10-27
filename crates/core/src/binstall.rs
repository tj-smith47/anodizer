use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context as _, Result};

use crate::archive_name::{
    archive_format_for_target, binstall_pkg_fmt, default_archive_name_template,
    global_default_archive_format, render_archive_asset_name_with_variant,
};
use crate::config::{ArchiveConfig, BinstallConfig, BinstallOverride, CrateConfig};
use crate::context::Context;

/// Sentinel substituted into the rendered tag + asset name in place of the
/// release version, then swapped for cargo-binstall's own `{ version }` token.
/// Picked to be vanishingly unlikely to appear in a real project/version string
/// so the post-render substitution is unambiguous.
const VERSION_SENTINEL: &str = "__ANODIZER_BINSTALL_VERSION__";

/// Generate or update `[package.metadata.binstall]` in a crate's Cargo.toml
/// based on the provided BinstallConfig.  The `pkg_url` field is rendered
/// through the template engine so that variables like `{{ .Version }}` and
/// `{{ .Target }}` are expanded.
///
/// # Auto-derivation
///
/// When `binstall.enabled` is set and the user supplied **neither** a top-level
/// `pkg_url` **nor** any `overrides`, anodizer auto-derives a per-target
/// `overrides.<rust-triple>` for every configured build target. Each derived
/// override's `pkg_url` is the full GitHub release download URL for that
/// target's archive — its asset name rendered through the *same*
/// `archive.name_template` the archive stage uses, with the version positions
/// expressed as cargo-binstall's `{ version }` token so the URL resolves for
/// whatever version is being installed. Because the asset name is derived from
/// the single source of truth ([`crate::archive_name`]), a derived URL
/// can never drift from the asset the release actually uploads (the "binstall
/// 404" class is eliminated by construction).
///
/// A user-supplied `pkg_url` or any `overrides` entry suppresses
/// auto-derivation entirely — manual values always win.
///
/// The update is performed in place: anodizer re-writes only the keys it owns
/// (`pkg-url`, `bin-dir`, `pkg-fmt`, and the `overrides` sub-table). Any other
/// key a user added by hand — cargo-binstall's `disabled-strategies`, the
/// `[package.metadata.binstall.signing]` sub-table, or features anodizer does
/// not yet model — is preserved verbatim. An owned key that is now unset in
/// config is cleared, but unknown keys still survive.
pub fn generate_binstall_metadata(
    crate_cfg: &CrateConfig,
    config: &BinstallConfig,
    default_targets: &[String],
    ctx: &mut Context,
    dry_run: bool,
) -> Result<()> {
    let cargo_toml_path = Path::new(&crate_cfg.path).join("Cargo.toml");
    let content = std::fs::read_to_string(&cargo_toml_path).with_context(|| {
        format!(
            "failed to read {}",
            crate::path_util::display_path(&cargo_toml_path)
        )
    })?;

    let mut doc = content.parse::<toml_edit::DocumentMut>().with_context(|| {
        format!(
            "failed to parse {}",
            crate::path_util::display_path(&cargo_toml_path)
        )
    })?;

    // Render the anodizer-owned values up front so a template error aborts
    // before any mutation (and before the dry-run short-circuit reports
    // success on a config that would have failed).
    let rendered_pkg_url =
        match config.pkg_url {
            Some(ref pkg_url) => Some(ctx.render_template(pkg_url).with_context(|| {
                format!("failed to render binstall pkg_url template: {}", pkg_url)
            })?),
            None => None,
        };

    // Precedence: a user-supplied top-level `pkg_url` or any explicit
    // `overrides` entry takes full manual control. Auto-derivation engages only
    // when the user supplied NEITHER — the common case where anodizer already
    // knows every fact (owner/repo, tag template, per-target asset names) the
    // metadata needs.
    let user_supplied_overrides = config.overrides.as_ref().is_some_and(|o| !o.is_empty());
    let rendered_overrides = if config.pkg_url.is_none() && !user_supplied_overrides {
        let derived = derive_overrides(crate_cfg, default_targets, ctx)?;
        match derived {
            Some(map) => render_overrides_map(&map, ctx)?,
            None => None,
        }
    } else {
        render_overrides(config, ctx)?
    };

    let log = ctx.logger("build");
    if dry_run {
        log.status(&format!(
            "(dry-run) would update [package.metadata.binstall] in {}",
            crate::path_util::display_path(&cargo_toml_path)
        ));
        return Ok(());
    }

    // Ensure [package.metadata] exists
    let package = doc
        .get_mut("package")
        .and_then(|p| p.as_table_mut())
        .with_context(|| {
            format!(
                "no [package] table in {}",
                crate::path_util::display_path(&cargo_toml_path)
            )
        })?;

    if !package.contains_key("metadata") {
        package.insert("metadata", toml_edit::Item::Table(toml_edit::Table::new()));
    }

    let metadata = package
        .get_mut("metadata")
        .and_then(|m| m.as_table_mut())
        .with_context(|| {
            format!(
                "[package].metadata is not a table in {}",
                crate::path_util::display_path(&cargo_toml_path)
            )
        })?;

    normalize_binstall_to_table(metadata).with_context(|| {
        format!(
            "[package.metadata.binstall] is neither a table nor an inline table in {}",
            crate::path_util::display_path(&cargo_toml_path)
        )
    })?;

    // Merge in place: mutate the existing table so unknown keys
    // (disabled-strategies, signing, future unknowns) survive.
    let binstall = metadata
        .get_mut("binstall")
        .and_then(|b| b.as_table_mut())
        .with_context(|| {
            format!(
                "[package.metadata.binstall] is not a table in {}",
                crate::path_util::display_path(&cargo_toml_path)
            )
        })?;

    set_or_remove_str(binstall, "pkg-url", rendered_pkg_url.as_deref());
    set_or_remove_str(binstall, "bin-dir", config.bin_dir.as_deref());
    set_or_remove_str(binstall, "pkg-fmt", config.pkg_fmt.as_deref());

    match rendered_overrides {
        Some(overrides_table) => {
            binstall.insert("overrides", toml_edit::Item::Table(overrides_table));
        }
        None => {
            binstall.remove("overrides");
        }
    }

    let updated = doc.to_string();
    // Rewriting identical bytes still moves the manifest's mtime, which a tool
    // comparing mtimes reads as an edit.
    if updated == content {
        log.verbose(&format!(
            "[package.metadata.binstall] in {} is already current",
            crate::path_util::display_path(&cargo_toml_path)
        ));
        return Ok(());
    }
    std::fs::write(&cargo_toml_path, updated).with_context(|| {
        format!(
            "failed to write {}",
            crate::path_util::display_path(&cargo_toml_path)
        )
    })?;
    // Register the write as anodizer's own expected working-tree residue so
    // the publish clean-tree guard doesn't flag it as operator drift when a
    // sibling crate publishes later in the same run. Repo-relative,
    // `/`-separated — the shape `git status --porcelain` reports.
    let dir = crate_cfg
        .path
        .trim_start_matches("./")
        .trim_end_matches('/');
    let rel = if dir.is_empty() || dir == "." {
        "Cargo.toml".to_string()
    } else {
        format!("{dir}/Cargo.toml")
    };
    ctx.record_tree_mutation(rel);

    log.status(&format!(
        "updated [package.metadata.binstall] in {}",
        crate::path_util::display_path(&cargo_toml_path)
    ));

    Ok(())
}

/// Ensure `metadata.binstall` is a header table so the in-place merge can
/// mutate it. Three shapes are handled:
///
/// - **missing** — insert an empty header table.
/// - **header table** — already correct; left untouched.
/// - **inline table** (`binstall = { pkg-url = "…" }`) — converted to a header
///   table, preserving every key/value (including user-authored ones anodizer
///   does not model) so an inline-metadata user isn't hard-blocked.
///
/// Returns an error only when `binstall` is present but is neither a table nor
/// an inline table (e.g. a scalar/array), which is a malformed manifest.
fn normalize_binstall_to_table(metadata: &mut toml_edit::Table) -> Result<()> {
    match metadata.get("binstall") {
        None => {
            metadata.insert("binstall", toml_edit::Item::Table(toml_edit::Table::new()));
            Ok(())
        }
        Some(item) if item.is_table() => Ok(()),
        Some(item) => {
            let inline = item.as_inline_table().with_context(|| {
                "[package.metadata.binstall] is neither a table nor an inline table".to_string()
            })?;
            // Rebuild as a header table, carrying every existing key/value
            // (anodizer-owned and unknown alike) so nothing is dropped.
            let mut table = toml_edit::Table::new();
            for (k, v) in inline.iter() {
                table.insert(k, toml_edit::Item::Value(v.clone()));
            }
            metadata.insert("binstall", toml_edit::Item::Table(table));
            Ok(())
        }
    }
}

/// Set `key` to `value` when present, or remove it when `None`. Removing a
/// now-unset anodizer-owned key keeps the merge faithful to config while
/// leaving sibling unknown keys intact.
fn set_or_remove_str(table: &mut toml_edit::Table, key: &str, value: Option<&str>) {
    match value {
        Some(v) => {
            table.insert(key, toml_edit::value(v));
        }
        None => {
            table.remove(key);
        }
    }
}

/// Render the per-target `overrides` sub-table from config, or `None` when no
/// overrides are configured. Override `pkg_url` templates are rendered through
/// the context so anodizer tokens expand while cargo-binstall's own `{ ... }`
/// tokens survive intact.
fn render_overrides(config: &BinstallConfig, ctx: &Context) -> Result<Option<toml_edit::Table>> {
    let Some(ref overrides) = config.overrides else {
        return Ok(None);
    };
    if overrides.is_empty() {
        return Ok(None);
    }
    render_overrides_map(overrides, ctx)
}

/// Render a `<triple> -> BinstallOverride` map into a TOML `overrides` table.
/// Shared by the user-supplied path ([`render_overrides`]) and the
/// auto-derived path so both emit identical `[…overrides.<triple>]` headers.
/// `pkg_url` values are rendered through the context so any anodizer tokens
/// expand while cargo-binstall's own `{ ... }` tokens survive intact.
fn render_overrides_map(
    overrides: &BTreeMap<String, BinstallOverride>,
    ctx: &Context,
) -> Result<Option<toml_edit::Table>> {
    if overrides.is_empty() {
        return Ok(None);
    }
    let mut overrides_table = toml_edit::Table::new();
    // Render as proper [package.metadata.binstall.overrides.<triple>]
    // headers rather than an inline dotted key.
    overrides_table.set_implicit(true);
    // BTreeMap iteration is sorted, so emission order is deterministic.
    for (triple, ovr) in overrides {
        let mut entry = toml_edit::Table::new();
        if let Some(ref pkg_url) = ovr.pkg_url {
            let rendered = ctx.render_template(pkg_url).with_context(|| {
                format!("failed to render binstall overrides.{triple} pkg_url template: {pkg_url}")
            })?;
            entry.insert("pkg-url", toml_edit::value(rendered));
        }
        if let Some(ref pkg_fmt) = ovr.pkg_fmt {
            entry.insert("pkg-fmt", toml_edit::value(pkg_fmt.as_str()));
        }
        if let Some(ref bin_dir) = ovr.bin_dir {
            entry.insert("bin-dir", toml_edit::value(bin_dir.as_str()));
        }
        overrides_table.insert(triple, toml_edit::Item::Table(entry));
    }
    Ok(Some(overrides_table))
}

// Auto-derivation

/// Auto-derive a per-target `overrides` map for `crate_cfg` when binstall is
/// enabled but the user supplied no `pkg_url`/`overrides`.
///
/// For every configured build target, the override's `pkg_url` is the full
/// GitHub release download URL for that target's archive, with the version
/// positions expressed as cargo-binstall's `{ version }` token. The asset name
/// is rendered through the *same* `archive.name_template` the archive stage
/// uses (via [`crate::archive_name`]), so the URL is byte-identical to
/// the asset the release uploads — no drift, no 404.
///
/// Returns `None` (no derivation) when the crate has no release repo, no
/// binstallable archive entry, or no resolvable targets; the surrounding
/// `binstall.enabled` block then emits whatever the user explicitly set
/// (possibly nothing), preserving the manual escape hatch.
fn derive_overrides(
    crate_cfg: &CrateConfig,
    default_targets: &[String],
    ctx: &mut Context,
) -> Result<Option<BTreeMap<String, BinstallOverride>>> {
    let Some((owner, repo, download_base)) = release_repo(crate_cfg, ctx) else {
        return Ok(None);
    };

    // Per-target asset filenames rendered with the sentinel stamped as the
    // version, so each name's version positions can be swapped for
    // cargo-binstall's `{ version }` token below. Shared with the `curl | sh`
    // installer's case table via [`crate_archive_asset_names`], so a binstall
    // `pkg_url` and an installer URL for the same target can never disagree.
    let version_vars = binstall_version_vars(ctx);
    let assets = {
        let mut scope = crate::crate_scope::CrateScope::overriding(ctx, version_vars.clone());
        crate_archive_asset_names(crate_cfg, default_targets, &mut scope)
    };
    let Some(assets) = assets? else {
        return Ok(None);
    };

    // The tag the release uploads under, with the version expressed as the
    // cargo-binstall `{ version }` token. Rendered once (target-independent) by
    // stamping the sentinel as the version, then swapping it for `{ version }`.
    let tag_with_token = render_tag_with_version_token(crate_cfg, ctx, version_vars)?;

    let mut map: BTreeMap<String, BinstallOverride> = BTreeMap::new();
    for (target, asset) in &assets {
        let Some(pkg_fmt) = binstall_pkg_fmt(&asset.format) else {
            // A format cargo-binstall cannot binstall (binary / none): no usable
            // override for this target. Skip it rather than emit an unresolvable
            // pkg_fmt.
            continue;
        };
        let asset_with_token = asset.asset_name.replace(VERSION_SENTINEL, "{ version }");
        // cargo-binstall's own default looks under `<name>-<target>-v<version>/`,
        // which no archive this stage writes uses.
        let bin_dir = (pkg_fmt != "bin").then(|| match &asset.wrap_dir {
            Some(dir) => format!(
                "{}/{{ bin }}{{ binary-ext }}",
                dir.replace(VERSION_SENTINEL, "{ version }")
            ),
            None => "{ bin }{ binary-ext }".to_string(),
        });
        let pkg_url = format!(
            "{download_base}/{owner}/{repo}/releases/download/{tag_with_token}/{asset_with_token}"
        );
        map.insert(
            target.clone(),
            BinstallOverride {
                pkg_url: Some(pkg_url),
                pkg_fmt: Some(pkg_fmt.to_string()),
                bin_dir,
            },
        );
    }

    if map.is_empty() {
        return Ok(None);
    }
    Ok(Some(map))
}

/// One released archive asset: the configured archive `format` string and the
/// byte-exact filename the archive stage uploads for a single build target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveAssetName {
    /// The archive format string (`tar.gz`, `zip`, …) — its file extension.
    pub format: String,
    /// The full asset filename (`name_template` stem + format extension),
    /// byte-identical to what the archive stage writes.
    pub asset_name: String,
    /// The directory the archive stage wraps the archive's files in
    /// (`wrap_in_directory`), rendered as the stage renders it; `None` when
    /// the files sit at the archive root or the format is `binary`.
    pub wrap_dir: Option<String>,
}

/// Render the byte-exact archive asset filename the archive stage will upload
/// for every released target of `crate_cfg`'s primary (binstallable) archive,
/// keyed by target triple, using the version/project template vars currently
/// set on `ctx`.
///
/// This is the single source of truth shared by cargo-binstall `pkg_url`
/// derivation (`derive_overrides`) and the `curl | sh` remote installer's
/// per-`os-arch` `case` table ([`crate::installer::render_installer_cases`]):
/// both must resolve to the same asset or a consumer hits a 404, so both render
/// through the *same* `archive.name_template` + `format_overrides` the archive
/// stage uses (via [`crate::archive_name`]), with each target's amd64
/// micro-arch level derived from the build env
/// ([`crate::build_env::config_time_amd64_variant`]) so a v2/v3-tuned group's
/// suffixed asset name is reproduced too. Returns `None` when the crate
/// exposes no binstallable archive or produces no targets.
pub fn crate_archive_asset_names(
    crate_cfg: &CrateConfig,
    default_targets: &[String],
    ctx: &mut Context,
) -> Result<Option<BTreeMap<String, ArchiveAssetName>>> {
    let Some(archive) = binstallable_archive(crate_cfg) else {
        return Ok(None);
    };
    let targets = derive_target_list(crate_cfg, default_targets, ctx);
    if targets.is_empty() {
        return Ok(None);
    }

    // The name template the archive stage will use for this crate (user's
    // `name_template:` wins; otherwise the canonical default — multi-crate when
    // the archive stage's own work list holds more than one crate).
    let name_template = archive
        .name_template
        .clone()
        .unwrap_or_else(|| default_archive_name_template(ctx));
    let global_default_format = global_default_archive_format(ctx);
    let global_overrides = crate::archive_name::global_format_overrides(ctx);

    // `format: binary` names each asset after the BINARY it holds rather than
    // the project, so its default template differs — the same rule the archive
    // stage applies (an explicit `name_template:` still wins).
    let binary_name_template = archive
        .name_template
        .clone()
        .unwrap_or_else(|| crate::archive_name::DEFAULT_BINARY_NAME_TEMPLATE.to_string());
    let render_all = |ctx: &mut Context| -> Result<BTreeMap<String, ArchiveAssetName>> {
        let mut map: BTreeMap<String, ArchiveAssetName> = BTreeMap::new();
        for target in &targets {
            // The build stage seeds the per-target vars BEFORE it renders a
            // build's `binary:`, so a templated binary name is resolved
            // against THIS target's values here too. Without the seed it
            // would read the values the previous iteration's asset-name
            // render left behind.
            crate::archive_name::seed_target_vars(ctx, target);
            // The archive stage groups its binaries by target before naming
            // the asset after the first one, so a crate whose builds split by
            // platform binds a different `Binary` on each target.
            let binary = crate::build_plan::archive_binary_name(
                crate_cfg,
                archive.ids.as_deref(),
                archive.binaries.as_deref(),
                target,
                default_targets,
                |t| ctx.render_template(t),
            );
            ctx.template_vars_mut().set("Binary", &binary);
            let format = archive_format_for_target(
                &archive,
                target,
                &global_overrides,
                &global_default_format,
            );
            // The archive stage names a v2/v3-tuned group's asset with the
            // amd64 micro-arch level detected from the build env; derive the
            // same level from config so the derived name cannot silently fall
            // to the baseline (the binstall/installer 404 class).
            let amd64_variant = crate::build_env::config_time_amd64_variant(
                crate_cfg,
                target,
                default_targets,
                ctx,
            )?;
            let template = if format == crate::artifact::FORMAT_BINARY {
                &binary_name_template
            } else {
                &name_template
            };
            let asset_name = render_archive_asset_name_with_variant(
                ctx,
                template,
                target,
                &format,
                amd64_variant.as_deref(),
            )?;
            let wrap_dir = if format == crate::artifact::FORMAT_BINARY {
                None
            } else {
                match &archive.wrap_in_directory {
                    Some(crate::config::WrapInDirectory::Bool(true)) => asset_name
                        .strip_suffix(&format!(".{format}"))
                        .map(str::to_string),
                    Some(crate::config::WrapInDirectory::Name(t)) if !t.is_empty() => {
                        Some(ctx.render_template(t).with_context(|| {
                            format!("render wrap_in_directory for {}/{target}", crate_cfg.name)
                        })?)
                    }
                    _ => None,
                }
            };
            map.insert(
                target.clone(),
                ArchiveAssetName {
                    format,
                    asset_name,
                    wrap_dir,
                },
            );
        }
        Ok(map)
    };

    // The archive stage seeds `Binary` for every format (its
    // `seed_target_context`), so a `name_template` naming the binary renders
    // there whatever the format. Binding it only for `format: binary` here made
    // the derived installer arms and `pkg_url` fail on a template the producer
    // accepts — the same drift class this module exists to close.
    let binary = ctx.template_vars().get("Binary").cloned();
    // A caller inside the crate's own scope has `ProjectName` bound to the
    // crate whatever the archive stage decides, so the name is bound here.
    let project_name = crate::archive_name::archive_project_name(
        ctx,
        &crate_cfg.name,
        crate::archive_name::archives_more_than_one_crate(ctx),
    );
    let mut scope = crate::crate_scope::CrateScope::overriding(
        ctx,
        vec![("Binary", binary), ("ProjectName", Some(project_name))],
    );
    let rendered = render_all(&mut scope);
    Ok(Some(rendered?))
}

/// Resolve the release repo `(owner, repo, download_base)` for `crate_cfg`,
/// rendering any templates in the owner/name. Returns `None` when no GitHub /
/// GitLab / Gitea release repo is configured (auto-derivation cannot build a
/// download URL without one).
fn release_repo(crate_cfg: &CrateConfig, ctx: &Context) -> Option<(String, String, String)> {
    let release = crate_cfg.release.as_ref()?;
    // GitLab and Gitea use the same
    // `<base>/<owner>/<repo>/releases/download/<tag>/<asset>` path shape as
    // GitHub; the base is the forge's configured download host.
    let (repo_cfg, forge) = if let Some(gh) = release.github.as_ref() {
        (gh, crate::scm::ScmTokenType::GitHub)
    } else if let Some(gl) = release.gitlab.as_ref() {
        (gl, crate::scm::ScmTokenType::GitLab)
    } else {
        (release.gitea.as_ref()?, crate::scm::ScmTokenType::Gitea)
    };
    let base = crate::download_url::forge_download_base(&ctx.config, forge);
    let owner = ctx.render_template(&repo_cfg.owner).ok()?;
    let repo = ctx.render_template(&repo_cfg.name).ok()?;
    if owner.is_empty() || repo.is_empty() {
        return None;
    }
    Some((owner, repo, base))
}

/// Pick the archive entry cargo-binstall should install from.
///
/// A `meta: true` entry is excluded first, and that exclusion governs the
/// fallback too: such an entry packs no binaries, so it can never be the
/// archive a download URL points at. Among the entries that remain, the first
/// whose default format is binstallable (tar.gz / zip / …) wins, because the
/// primary archive is the one consumers fetch and auxiliary entries (e.g. a
/// `tar.xz`/`tar.zst` `-extra` entry) are skipped. When none of them declares
/// a binstallable default format the first remaining entry stands in, and a
/// crate whose archives are all `meta: true` yields `None`.
pub(crate) fn binstallable_archive(crate_cfg: &CrateConfig) -> Option<ArchiveConfig> {
    // The entries the archive stage writes: an unset `archives:` is one
    // default entry, and `archives: false` is none.
    let configs = crate::archive_selection::effective_archive_configs(crate_cfg);
    // A `meta: true` entry packs no binaries, so the archive stage binds an
    // EMPTY `{{ .Binary }}` while naming it. Deriving its name from a build's
    // binary would resolve an asset the release never writes.
    let packing: Vec<&ArchiveConfig> = configs
        .iter()
        .filter(|a| !a.meta.unwrap_or(false))
        .collect();
    packing
        .iter()
        .find(|a| {
            a.formats
                .as_ref()
                .and_then(|f| f.first())
                .map(|fmt| binstall_pkg_fmt(fmt).is_some())
                .unwrap_or(true)
        })
        .or(packing.first())
        .map(|a| (*a).clone())
}

/// Resolve the full set of target triples binstall metadata must cover for
/// `crate_cfg`: the union of each producing, non-skipped build's targets (a
/// build's own `targets:` when set, else the global `default_targets`),
/// de-duplicated. Routed through the build-synthesis SSOT
/// ([`crate::build_plan::crate_target_list`]) so the derived override set equals
/// the asset set the build stage actually releases — a library crate with no
/// default binary (or a `binary: None` build with no matching `--bin`) compiles
/// nothing and so contributes no targets.
///
/// The `skip:` gate is the same one the binary derivation applies: a triple
/// whose only build is skipped produces no archive, so an override naming it
/// would resolve to a download URL the release never uploads.
fn derive_target_list(
    crate_cfg: &CrateConfig,
    default_targets: &[String],
    ctx: &Context,
) -> Vec<String> {
    crate::build_plan::crate_target_list_in(ctx, crate_cfg, default_targets)
}

/// Render the crate's tag template with the version expressed as
/// cargo-binstall's `{ version }` token. Stamps the [`VERSION_SENTINEL`] as the
/// version, renders, then swaps the sentinel for `{ version }`.
fn render_tag_with_version_token(
    crate_cfg: &CrateConfig,
    ctx: &mut Context,
    version_vars: Vec<(&'static str, Option<String>)>,
) -> Result<String> {
    let tag_template = crate::release_tag::release_tag_template(crate_cfg);

    let rendered = crate::crate_scope::CrateScope::overriding(ctx, version_vars)
        .render_template(&tag_template);
    let rendered = rendered
        .with_context(|| format!("failed to render binstall tag template: {tag_template}"))?;
    if rendered.trim().is_empty() {
        anyhow::bail!(
            concat!(
                "binstall: the release tag for crate '{}' is empty, so the generated ",
                "`pkg_url` would omit the release and 404 for every user. {}"
            ),
            crate_cfg.name,
            crate::release_tag::EMPTY_RELEASE_TAG_HELP
        );
    }
    Ok(rendered.replace(VERSION_SENTINEL, "{ version }"))
}

/// The version variables the derived `pkg_url` is rendered with.
///
/// cargo-binstall fills `{ version }` with the crates.io version, which Cargo
/// writes normalized (`2024.1.15`). When the release's `Version` is that
/// same text, the sentinel stands in for it and becomes the token. When the
/// tag spells it otherwise (`v2024.01.15`, `v1.2`), the token would give a
/// tag and an asset name the release never made, so the URL is written with
/// the release's own tag and asset names: the metadata is published with
/// this one crate version, so a literal URL is the one that resolves.
fn binstall_version_vars(ctx: &Context) -> Vec<(&'static str, Option<String>)> {
    let version = ctx.version();
    if version.is_empty() || crate::git::normalized_version(&version) == version {
        return sentinel_version_vars();
    }
    ["Version", "RawVersion", "Tag"]
        .into_iter()
        .map(|k| (k, ctx.template_vars().get(k).cloned()))
        .collect()
}

/// The version-related template vars (`Version`, `RawVersion`, `Tag`) set
/// to the sentinel, for a [`crate::crate_scope::CrateScope::overriding`]
/// scope. Tag is stamped too so a `name_template` referencing `{{ Tag }}`
/// also picks up the sentinel; a literal `v<sentinel>` keeps it aligned with
/// the `v{ version }` tag the download URL targets.
fn sentinel_version_vars() -> Vec<(&'static str, Option<String>)> {
    vec![
        ("Version", Some(VERSION_SENTINEL.to_string())),
        ("RawVersion", Some(VERSION_SENTINEL.to_string())),
        ("Tag", Some(format!("v{VERSION_SENTINEL}"))),
    ]
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};

    use super::*;
    use crate::config::{
        ArchiveConfig, ArchivesConfig, BinstallConfig, BinstallOverride, BuildConfig, Config,
        FormatOverride, GitHubConfig, ReleaseConfig,
    };
    use crate::context::{Context, ContextOptions};

    fn make_ctx() -> Context {
        let config = Config {
            project_name: "myapp".to_string(),
            ..Default::default()
        };
        let mut ctx = Context::new(config, ContextOptions::default());
        // Variant derivation consults the process env at every cargo flags
        // tier; seal so an exported RUSTFLAGS cannot leak into fixtures.
        ctx.set_env_source(crate::MapEnvSource::new());
        ctx.template_vars_mut().set("Version", "1.0.0");
        ctx.template_vars_mut().set("ProjectName", "myapp");
        ctx
    }

    /// Drive [`generate_binstall_metadata`] against a temp-dir crate with the
    /// given binstall config. The synthesized `CrateConfig` carries no archives
    /// / release / builds, so auto-derivation is inert unless the test supplies
    /// a richer crate via [`gen_with_crate`] — matching the bare
    /// `(path, cfg, ctx)` call shape the surrounding tests use.
    fn gen_meta(path: &str, cfg: &BinstallConfig, ctx: &mut Context, dry_run: bool) -> Result<()> {
        let crate_cfg = CrateConfig {
            name: "myapp".to_string(),
            path: path.to_string(),
            ..Default::default()
        };
        generate_binstall_metadata(&crate_cfg, cfg, &[], ctx, dry_run)
    }

    /// Like [`gen`] but with a caller-supplied `CrateConfig` (path is forced to
    /// `path`) and an explicit `default_targets` list, for auto-derivation tests.
    fn gen_with_crate(
        path: &str,
        mut crate_cfg: CrateConfig,
        cfg: &BinstallConfig,
        default_targets: &[String],
        ctx: &mut Context,
    ) -> Result<()> {
        crate_cfg.path = path.to_string();
        generate_binstall_metadata(&crate_cfg, cfg, default_targets, ctx, false)
    }

    #[test]
    fn a_table_that_is_already_current_leaves_the_manifest_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest = tmp.path().join("Cargo.toml");
        std::fs::write(
            &manifest,
            "[package]\nname = \"myapp\"\nversion = \"1.0.0\"\n",
        )
        .unwrap();
        let binstall_cfg = BinstallConfig {
            enabled: Some(true),
            pkg_url: Some("https://example.com/{ version }.tar.gz".to_string()),
            bin_dir: None,
            pkg_fmt: None,
            overrides: None,
        };
        let path = tmp.path().to_str().unwrap();
        gen_meta(path, &binstall_cfg, &mut make_ctx(), false).unwrap();
        let written = std::fs::read(&manifest).unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        std::fs::File::options()
            .write(true)
            .open(&manifest)
            .unwrap()
            .set_modified(old)
            .unwrap();

        let mut ctx = make_ctx();
        gen_meta(path, &binstall_cfg, &mut ctx, false).unwrap();

        assert_eq!(std::fs::read(&manifest).unwrap(), written);
        assert_eq!(
            std::fs::metadata(&manifest).unwrap().modified().unwrap(),
            old,
            "an unchanged table must not touch the manifest, or cargo rebuilds the crate"
        );
        assert!(
            ctx.tree_mutations().is_empty(),
            "{:?}",
            ctx.tree_mutations()
        );
    }

    #[test]
    fn write_records_tree_mutation_for_clean_tree_guard() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("Cargo.toml"),
            "[package]\nname = \"myapp\"\nversion = \"1.0.0\"\n",
        )
        .unwrap();
        let binstall_cfg = BinstallConfig {
            enabled: Some(true),
            pkg_url: Some("https://example.com/{ version }.tar.gz".to_string()),
            bin_dir: None,
            pkg_fmt: None,
            overrides: None,
        };
        let mut ctx = make_ctx();
        let path = tmp.path().to_str().unwrap();
        gen_meta(path, &binstall_cfg, &mut ctx, false).unwrap();
        assert!(
            ctx.tree_mutations()
                .contains(&format!("{}/Cargo.toml", path.trim_end_matches('/'))),
            "write must be registered as expected residue: {:?}",
            ctx.tree_mutations()
        );

        // Dry-run performs no write and must record nothing.
        let mut dry_ctx = make_ctx();
        gen_meta(path, &binstall_cfg, &mut dry_ctx, true).unwrap();
        assert!(dry_ctx.tree_mutations().is_empty());
    }

    #[test]
    fn test_generate_binstall_metadata_inserts_section() {
        let tmp = tempfile::tempdir().unwrap();
        let cargo_toml = tmp.path().join("Cargo.toml");
        std::fs::write(
            &cargo_toml,
            r#"[package]
name = "myapp"
version = "1.0.0"
edition = "2024"
"#,
        )
        .unwrap();

        let binstall_cfg = BinstallConfig {
            enabled: Some(true),
            pkg_url: Some(
                "https://github.com/myorg/myapp/releases/download/v{{ .Version }}/myapp-{{ .Version }}-{ target }.tar.gz"
                    .to_string(),
            ),
            bin_dir: Some("{ bin }{ binary-ext }".to_string()),
            pkg_fmt: Some("tgz".to_string()),
            overrides: None,
        };

        let mut ctx = make_ctx();
        gen_meta(tmp.path().to_str().unwrap(), &binstall_cfg, &mut ctx, false).unwrap();

        let updated = std::fs::read_to_string(&cargo_toml).unwrap();
        let doc = updated.parse::<toml_edit::DocumentMut>().unwrap();

        let binstall = &doc["package"]["metadata"]["binstall"];
        assert!(
            binstall.as_table().is_some(),
            "binstall section should exist as a table"
        );
        assert_eq!(binstall["pkg-fmt"].as_str().unwrap(), "tgz");
        assert_eq!(
            binstall["bin-dir"].as_str().unwrap(),
            "{ bin }{ binary-ext }"
        );
        // The pkg-url should have the template variable rendered
        let pkg_url = binstall["pkg-url"].as_str().unwrap();
        assert!(
            pkg_url.contains("1.0.0"),
            "pkg-url should have Version rendered, got: {pkg_url}"
        );
    }

    #[test]
    fn test_generate_binstall_metadata_dry_run() {
        let tmp = tempfile::tempdir().unwrap();
        let cargo_toml = tmp.path().join("Cargo.toml");
        let original = r#"[package]
name = "myapp"
version = "1.0.0"
edition = "2024"
"#;
        std::fs::write(&cargo_toml, original).unwrap();

        let binstall_cfg = BinstallConfig {
            enabled: Some(true),
            pkg_url: Some("https://example.com".to_string()),
            bin_dir: None,
            pkg_fmt: None,
            overrides: None,
        };

        let mut ctx = make_ctx();
        gen_meta(tmp.path().to_str().unwrap(), &binstall_cfg, &mut ctx, true).unwrap();

        // File should be unchanged in dry-run mode
        let content = std::fs::read_to_string(&cargo_toml).unwrap();
        assert_eq!(content, original);
    }

    #[test]
    fn test_generate_binstall_metadata_missing_cargo_toml_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let binstall_cfg = BinstallConfig {
            enabled: Some(true),
            pkg_url: None,
            bin_dir: None,
            pkg_fmt: None,
            overrides: None,
        };

        let mut ctx = make_ctx();
        let result = gen_meta(tmp.path().to_str().unwrap(), &binstall_cfg, &mut ctx, false);
        assert!(result.is_err());
    }

    #[test]
    fn test_generate_binstall_metadata_emits_per_target_overrides() {
        let tmp = tempfile::tempdir().unwrap();
        let cargo_toml = tmp.path().join("Cargo.toml");
        std::fs::write(
            &cargo_toml,
            r#"[package]
name = "cfgd"
version = "1.0.0"
edition = "2024"
"#,
        )
        .unwrap();

        let mut overrides = BTreeMap::new();
        overrides.insert(
            "x86_64-unknown-linux-gnu".to_string(),
            BinstallOverride {
                pkg_url: Some(
                    "https://github.com/myorg/cfgd/releases/download/v{{ .Version }}/cfgd-{{ .Version }}-linux-amd64.tar.gz"
                        .to_string(),
                ),
                pkg_fmt: Some("tgz".to_string()),
                bin_dir: Some("{ bin }{ binary-ext }".to_string()),
            },
        );
        overrides.insert(
            "aarch64-apple-darwin".to_string(),
            BinstallOverride {
                pkg_url: Some(
                    "https://github.com/myorg/cfgd/releases/download/v{{ .Version }}/cfgd-{ version }-darwin-arm64.tar.gz"
                        .to_string(),
                ),
                pkg_fmt: Some("tgz".to_string()),
                bin_dir: None,
            },
        );

        let binstall_cfg = BinstallConfig {
            enabled: Some(true),
            pkg_url: None,
            bin_dir: None,
            pkg_fmt: None,
            overrides: Some(overrides),
        };

        let mut ctx = make_ctx();
        gen_meta(tmp.path().to_str().unwrap(), &binstall_cfg, &mut ctx, false).unwrap();

        let updated = std::fs::read_to_string(&cargo_toml).unwrap();
        let doc = updated.parse::<toml_edit::DocumentMut>().unwrap();

        let overrides_item = &doc["package"]["metadata"]["binstall"]["overrides"];
        assert!(
            overrides_item.as_table().is_some(),
            "binstall.overrides should exist as a table"
        );

        // linux-amd64 (go-arch) entry: Version rendered, asset name intact.
        let linux = &overrides_item["x86_64-unknown-linux-gnu"];
        assert!(
            linux.as_table().is_some(),
            "override sub-table should be a real table"
        );
        let linux_url = linux["pkg-url"].as_str().unwrap();
        assert!(
            linux_url.contains("cfgd-1.0.0-linux-amd64.tar.gz"),
            "linux pkg-url should be Version-rendered with go-arch asset name, got: {linux_url}"
        );
        assert!(
            !linux_url.contains("{{ .Version }}"),
            "anodizer token should be rendered, got: {linux_url}"
        );
        assert_eq!(linux["pkg-fmt"].as_str().unwrap(), "tgz");
        assert_eq!(linux["bin-dir"].as_str().unwrap(), "{ bin }{ binary-ext }");

        // darwin-arm64 (go-arch) entry.
        let darwin = &overrides_item["aarch64-apple-darwin"];
        assert!(darwin.as_table().is_some());
        let darwin_url = darwin["pkg-url"].as_str().unwrap();
        // The leading v{{ .Version }} is an anodizer token (rendered) while
        // `{ version }` is cargo-binstall's own token and must survive intact.
        assert!(
            darwin_url.contains("/v1.0.0/cfgd-{ version }-darwin-arm64.tar.gz"),
            "darwin pkg-url should render the anodizer token but leave cargo-binstall's `{{ version }}` intact, got: {darwin_url}"
        );

        // Triple keys contain `-` and must render as proper headers.
        assert!(
            updated.contains("[package.metadata.binstall.overrides.x86_64-unknown-linux-gnu]"),
            "override should render as a [...] header, got:\n{updated}"
        );
    }

    #[test]
    fn test_generate_binstall_metadata_preserves_user_authored_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let cargo_toml = tmp.path().join("Cargo.toml");
        // Seed a Cargo.toml whose binstall table already carries keys anodizer
        // does NOT model: cargo-binstall's `disabled-strategies` and the
        // `[package.metadata.binstall.signing]` sub-table. The in-place merge
        // must leave both untouched while (re)writing pkg-url / overrides.
        std::fs::write(
            &cargo_toml,
            r#"[package]
name = "myapp"
version = "1.0.0"
edition = "2024"

[package.metadata.binstall]
disabled-strategies = ["quick-install", "compile"]
pkg-url = "https://old.example.com/stale"

[package.metadata.binstall.signing]
algorithm = "minisign"
pubkey = "RWQABCDEF1234567890"
"#,
        )
        .unwrap();

        let mut overrides = BTreeMap::new();
        overrides.insert(
            "x86_64-unknown-linux-gnu".to_string(),
            BinstallOverride {
                pkg_url: Some(
                    "https://github.com/myorg/myapp/releases/download/v{{ .Version }}/myapp-linux.tar.gz"
                        .to_string(),
                ),
                pkg_fmt: Some("tgz".to_string()),
                bin_dir: None,
            },
        );

        let binstall_cfg = BinstallConfig {
            enabled: Some(true),
            pkg_url: Some(
                "https://github.com/myorg/myapp/releases/download/v{{ .Version }}/myapp-{ target }.tar.gz"
                    .to_string(),
            ),
            bin_dir: None,
            pkg_fmt: None,
            overrides: Some(overrides),
        };

        let mut ctx = make_ctx();
        gen_meta(tmp.path().to_str().unwrap(), &binstall_cfg, &mut ctx, false).unwrap();

        let updated = std::fs::read_to_string(&cargo_toml).unwrap();
        let doc = updated.parse::<toml_edit::DocumentMut>().unwrap();
        let binstall = &doc["package"]["metadata"]["binstall"];

        // Unknown keys survive verbatim.
        let strategies = binstall["disabled-strategies"].as_array().unwrap();
        let strategy_vals: Vec<&str> = strategies.iter().filter_map(|v| v.as_str()).collect();
        assert_eq!(
            strategy_vals,
            vec!["quick-install", "compile"],
            "disabled-strategies must survive the merge verbatim"
        );

        let signing = &binstall["signing"];
        assert!(
            signing.as_table().is_some(),
            "signing sub-table must survive the merge"
        );
        assert_eq!(signing["algorithm"].as_str().unwrap(), "minisign");
        assert_eq!(signing["pubkey"].as_str().unwrap(), "RWQABCDEF1234567890");

        // anodizer-owned keys are (re)written: pkg-url rendered to the new value.
        let pkg_url = binstall["pkg-url"].as_str().unwrap();
        assert!(
            pkg_url.contains("/v1.0.0/myapp-{ target }.tar.gz"),
            "pkg-url should be rewritten with the rendered Version, got: {pkg_url}"
        );
        assert!(
            !pkg_url.contains("old.example.com"),
            "stale anodizer-owned pkg-url should be replaced, got: {pkg_url}"
        );

        // overrides is anodizer-owned and freshly written.
        let linux = &binstall["overrides"]["x86_64-unknown-linux-gnu"];
        assert_eq!(linux["pkg-fmt"].as_str().unwrap(), "tgz");
        assert!(
            linux["pkg-url"]
                .as_str()
                .unwrap()
                .contains("/v1.0.0/myapp-linux.tar.gz")
        );
    }

    #[test]
    fn test_generate_binstall_metadata_clears_unset_owned_key_keeps_unknown() {
        let tmp = tempfile::tempdir().unwrap();
        let cargo_toml = tmp.path().join("Cargo.toml");
        // pkg-url present plus an unknown sibling key. Config omits pkg_url, so
        // the owned key must be cleared while the unknown key survives.
        std::fs::write(
            &cargo_toml,
            r#"[package]
name = "myapp"
version = "1.0.0"
edition = "2024"

[package.metadata.binstall]
disabled-strategies = ["compile"]
pkg-url = "https://old.example.com/stale"
"#,
        )
        .unwrap();

        let binstall_cfg = BinstallConfig {
            enabled: Some(true),
            pkg_url: None,
            bin_dir: None,
            pkg_fmt: None,
            overrides: None,
        };

        let mut ctx = make_ctx();
        gen_meta(tmp.path().to_str().unwrap(), &binstall_cfg, &mut ctx, false).unwrap();

        let updated = std::fs::read_to_string(&cargo_toml).unwrap();
        let doc = updated.parse::<toml_edit::DocumentMut>().unwrap();
        let binstall = &doc["package"]["metadata"]["binstall"];

        assert!(
            binstall.get("pkg-url").is_none(),
            "unset owned key should be cleared, got:\n{updated}"
        );
        let strategies = binstall["disabled-strategies"].as_array().unwrap();
        assert_eq!(strategies.len(), 1, "unknown key must survive clearing");
        assert_eq!(strategies.get(0).unwrap().as_str().unwrap(), "compile");
    }

    #[test]
    fn test_generate_binstall_metadata_merges_inline_table_preserving_unknown() {
        let tmp = tempfile::tempdir().unwrap();
        let cargo_toml = tmp.path().join("Cargo.toml");
        // A user with INLINE binstall metadata: `as_table_mut()` would return
        // None on this. The merge must convert it to a header table while
        // preserving the unknown `disabled-strategies` key.
        std::fs::write(
            &cargo_toml,
            r#"[package]
name = "myapp"
version = "1.0.0"
edition = "2024"
metadata.binstall = { pkg-url = "https://old.example.com/stale", disabled-strategies = ["compile"] }
"#,
        )
        .unwrap();

        let binstall_cfg = BinstallConfig {
            enabled: Some(true),
            pkg_url: Some(
                "https://github.com/myorg/myapp/releases/download/v{{ .Version }}/myapp-{ target }.tar.gz"
                    .to_string(),
            ),
            bin_dir: None,
            pkg_fmt: None,
            overrides: None,
        };

        let mut ctx = make_ctx();
        gen_meta(tmp.path().to_str().unwrap(), &binstall_cfg, &mut ctx, false).unwrap();

        let updated = std::fs::read_to_string(&cargo_toml).unwrap();
        let doc = updated.parse::<toml_edit::DocumentMut>().unwrap();
        let binstall = &doc["package"]["metadata"]["binstall"];

        // pkg-url rewritten with the rendered Version.
        let pkg_url = binstall["pkg-url"].as_str().unwrap();
        assert!(
            pkg_url.contains("/v1.0.0/myapp-{ target }.tar.gz")
                && !pkg_url.contains("old.example.com"),
            "inline pkg-url should be rewritten, got: {pkg_url}"
        );
        // Unknown key carried over from the inline table.
        let strategies = binstall["disabled-strategies"].as_array().unwrap();
        assert_eq!(strategies.len(), 1);
        assert_eq!(strategies.get(0).unwrap().as_str().unwrap(), "compile");
    }

    // Auto-derivation

    /// All six anodizer triples, the matrix the auto-derivation must cover.
    fn six_targets() -> Vec<String> {
        vec![
            "x86_64-unknown-linux-gnu".to_string(),
            "aarch64-unknown-linux-gnu".to_string(),
            "x86_64-apple-darwin".to_string(),
            "aarch64-apple-darwin".to_string(),
            "x86_64-pc-windows-msvc".to_string(),
            "aarch64-pc-windows-msvc".to_string(),
        ]
    }

    /// A crate mirroring anodizer's binary crate: an explicit
    /// `name_template: "{{ ProjectName }}-{{ Version }}-{{ Os }}-{{ Arch }}"`,
    /// `formats: [tar.gz]` with a windows→zip override, and a GitHub release.
    fn anodizer_like_crate() -> CrateConfig {
        let archive = ArchiveConfig {
            name_template: Some("{{ ProjectName }}-{{ Version }}-{{ Os }}-{{ Arch }}".to_string()),
            formats: Some(vec!["tar.gz".to_string()]),
            format_overrides: Some(vec![FormatOverride {
                os: "windows".to_string(),
                formats: Some(vec!["zip".to_string()]),
            }]),
            ..Default::default()
        };
        CrateConfig {
            name: "anodizer".to_string(),
            tag_template: Some("v{{ Version }}".to_string()),
            archives: ArchivesConfig::Configs(vec![archive]),
            release: Some(ReleaseConfig {
                github: Some(GitHubConfig {
                    owner: "tj-smith47".to_string(),
                    name: "anodizer".to_string(),
                    token: None,
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// The asset filename a binstall override resolves to, with the
    /// cargo-binstall `{ version }` token substituted back to the test version.
    fn override_asset(binstall: &toml_edit::Item, triple: &str, version: &str) -> String {
        let url = binstall["overrides"][triple]["pkg-url"].as_str().unwrap();
        let leaf = url.rsplit('/').next().unwrap();
        leaf.replace("{ version }", version)
    }

    /// cargo-binstall fills `{ version }` with the crates.io version, which
    /// Cargo writes as `2024.1.15`; a release of the tag `v2024.01.15` names
    /// its tag and assets `2024.01.15`. The derived `pkg-url` is therefore the
    /// literal URL of the uploaded asset, in a single crate, a lockstep
    /// workspace and a per-crate workspace (`app-v2024.02.03`).
    #[test]
    fn a_zero_padded_release_derives_the_literal_url_of_its_asset_in_every_config_mode() {
        use crate::test_helpers::tag_families::{
            SCOPE_MODES, padded_family_repo, padded_mode_ctx, padded_mode_version,
            scope_mode_config,
        };
        let repo = padded_family_repo();
        let targets = vec![
            "x86_64-unknown-linux-gnu".to_string(),
            "x86_64-pc-windows-msvc".to_string(),
        ];
        for mode in SCOPE_MODES {
            let work = tempfile::tempdir().unwrap();
            let config = scope_mode_config(mode, |c| {
                let dir = work.path().join(&c.name);
                std::fs::create_dir_all(dir.join("src")).unwrap();
                std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
                std::fs::write(
                    dir.join("Cargo.toml"),
                    format!(
                        "[package]\nname = \"{}\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
                        c.name
                    ),
                )
                .unwrap();
                c.path = dir.to_string_lossy().into_owned();
                c.archives = ArchivesConfig::Configs(vec![ArchiveConfig {
                    name_template: Some(
                        "{{ ProjectName }}_{{ Version }}_{{ Os }}_{{ Arch }}".to_string(),
                    ),
                    formats: Some(vec!["tar.gz".to_string()]),
                    format_overrides: Some(vec![FormatOverride {
                        os: "windows".to_string(),
                        formats: Some(vec!["zip".to_string()]),
                    }]),
                    ..Default::default()
                }]);
                c.release = Some(ReleaseConfig {
                    github: Some(GitHubConfig {
                        owner: "o".to_string(),
                        name: "demo".to_string(),
                        token: None,
                    }),
                    ..Default::default()
                });
            });
            let crates = config.crates.clone();
            let mut ctx = padded_mode_ctx(repo.path(), config, Default::default());
            let cfg = BinstallConfig {
                enabled: Some(true),
                ..Default::default()
            };
            for krate in &crates {
                let mut scope = crate::crate_scope::own_crate_scope(&mut ctx, &krate.name).unwrap();
                generate_binstall_metadata(krate, &cfg, &targets, &mut scope, false)
                    .unwrap_or_else(|e| panic!("{mode}/{}: {e:#}", krate.name));
                drop(scope);
                let (version, _) = padded_mode_version(mode, &krate.name);
                // Two crates that archive name their assets after the crate,
                // as the archive stage does.
                let (tag, project) = match (mode, krate.name.as_str()) {
                    ("per-crate", name) => (format!("{name}-v{version}"), name),
                    ("lockstep", name) => (format!("v{version}"), name),
                    _ => (format!("v{version}"), "demo"),
                };
                let toml =
                    std::fs::read_to_string(Path::new(&krate.path).join("Cargo.toml")).unwrap();
                let doc = toml.parse::<toml_edit::DocumentMut>().unwrap();
                let binstall = &doc["package"]["metadata"]["binstall"];
                for (triple, asset) in [
                    (
                        "x86_64-unknown-linux-gnu",
                        format!("{project}_{version}_linux_amd64.tar.gz"),
                    ),
                    (
                        "x86_64-pc-windows-msvc",
                        format!("{project}_{version}_windows_amd64.zip"),
                    ),
                ] {
                    let url = binstall["overrides"][triple]["pkg-url"].as_str().unwrap();
                    assert_eq!(
                        url,
                        format!("https://github.com/o/demo/releases/download/{tag}/{asset}"),
                        "{mode}/{}/{triple}",
                        krate.name
                    );
                }
            }
        }
    }

    /// `binstall: {enabled: true}` with the default archives writes a
    /// `pkg-url`, `pkg-fmt` and `bin-dir` for every target, inside the
    /// crate's own scope (where the build stage writes it), and the `pkg-url`
    /// names the asset the archive stage writes: the project's name for one
    /// crate named apart from the project, the crate's name when two crates
    /// archive.
    #[test]
    fn default_archives_derive_the_archive_stages_asset_in_every_config_mode() {
        use crate::test_helpers::tag_families::{
            SCOPE_MODES, padded_family_repo, padded_mode_ctx, padded_mode_version,
            scope_mode_config,
        };
        let repo = padded_family_repo();
        let targets = vec![
            "x86_64-unknown-linux-gnu".to_string(),
            "x86_64-pc-windows-msvc".to_string(),
        ];
        for mode in SCOPE_MODES {
            let work = tempfile::tempdir().unwrap();
            let config = scope_mode_config(mode, |c| {
                let dir = work.path().join(&c.name);
                std::fs::create_dir_all(dir.join("src")).unwrap();
                std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
                std::fs::write(
                    dir.join("Cargo.toml"),
                    format!(
                        "[package]\nname = \"{}\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
                        c.name
                    ),
                )
                .unwrap();
                c.path = dir.to_string_lossy().into_owned();
                c.release = Some(ReleaseConfig {
                    github: Some(GitHubConfig {
                        owner: "o".to_string(),
                        name: "demo".to_string(),
                        token: None,
                    }),
                    ..Default::default()
                });
            });
            let crates = config.crates.clone();
            let mut ctx = padded_mode_ctx(repo.path(), config, Default::default());
            let cfg = BinstallConfig {
                enabled: Some(true),
                ..Default::default()
            };
            for krate in &crates {
                let (version, _) = padded_mode_version(mode, &krate.name);
                let tag = match mode {
                    "per-crate" => format!("{}-v{version}", krate.name),
                    _ => format!("v{version}"),
                };
                let mut scope =
                    crate::crate_scope::CrateScope::enter(&mut ctx, krate, &tag).unwrap();
                generate_binstall_metadata(krate, &cfg, &targets, &mut scope, false)
                    .unwrap_or_else(|e| panic!("{mode}/{}: {e:#}", krate.name));
                drop(scope);
                let project = if mode == "single" {
                    "demo"
                } else {
                    &krate.name
                };
                let toml =
                    std::fs::read_to_string(Path::new(&krate.path).join("Cargo.toml")).unwrap();
                let doc = toml.parse::<toml_edit::DocumentMut>().unwrap();
                let binstall = &doc["package"]["metadata"]["binstall"];
                for (triple, os, fmt, pkg_fmt) in [
                    ("x86_64-unknown-linux-gnu", "linux", "tar.gz", "tgz"),
                    ("x86_64-pc-windows-msvc", "windows", "tar.gz", "tgz"),
                ] {
                    let entry = &binstall["overrides"][triple];
                    assert_eq!(
                        entry["pkg-url"].as_str(),
                        Some(
                            format!(
                                "https://github.com/o/demo/releases/download/{tag}/{project}_{version}_{os}_amd64.{fmt}"
                            )
                            .as_str()
                        ),
                        "{mode}/{}/{triple}",
                        krate.name
                    );
                    assert_eq!(entry["pkg-fmt"].as_str(), Some(pkg_fmt), "{mode}/{triple}");
                    assert_eq!(
                        entry["bin-dir"].as_str(),
                        Some("{ bin }{ binary-ext }"),
                        "{mode}/{triple}"
                    );
                }
            }
        }
    }

    #[test]
    fn auto_derive_covers_all_six_triples_matching_archive_names() {
        let tmp = tempfile::tempdir().unwrap();
        let cargo_toml = tmp.path().join("Cargo.toml");
        std::fs::write(
            &cargo_toml,
            "[package]\nname = \"anodizer\"\nversion = \"1.0.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        // A binstallable crate is a binary crate; declare the `--bin` so the
        // build-synthesis gate the override set now routes through sees a
        // producing default build (otherwise a no-bin crate derives nothing).
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/main.rs"), "fn main() {}\n").unwrap();

        // enabled: true, NOTHING else — the whole point.
        let cfg = BinstallConfig {
            enabled: Some(true),
            ..Default::default()
        };
        let mut ctx = make_ctx();
        ctx.config.project_name = "anodizer".to_string();
        ctx.template_vars_mut().set("ProjectName", "anodizer");
        let targets = six_targets();
        gen_with_crate(
            tmp.path().to_str().unwrap(),
            anodizer_like_crate(),
            &cfg,
            &targets,
            &mut ctx,
        )
        .unwrap();

        let updated = std::fs::read_to_string(&cargo_toml).unwrap();
        let doc = updated.parse::<toml_edit::DocumentMut>().unwrap();
        let binstall = &doc["package"]["metadata"]["binstall"];

        // Every triple got an override, and each override's asset name EQUALS
        // what the shared archive name-rendering produces for that target —
        // the byte-equality that kills the 404 class. Render the expectation
        // through the SAME core function the archive stage uses.
        let mut check_ctx = make_ctx();
        check_ctx.config.project_name = "anodizer".to_string();
        check_ctx.template_vars_mut().set("ProjectName", "anodizer");
        let name_tmpl = "{{ ProjectName }}-{{ Version }}-{{ Os }}-{{ Arch }}";
        for triple in &targets {
            let fmt = if triple.contains("windows") {
                "zip"
            } else {
                "tar.gz"
            };
            let expected = crate::archive_name::render_archive_asset_name_with_variant(
                &mut check_ctx,
                name_tmpl,
                triple,
                fmt,
                None,
            )
            .unwrap();
            let actual = override_asset(binstall, triple, "1.0.0");
            assert_eq!(
                actual, expected,
                "override asset for {triple} must equal the archive stage's name"
            );

            // pkg-fmt matches the format.
            let pkg_fmt = binstall["overrides"][triple]["pkg-fmt"].as_str().unwrap();
            assert_eq!(pkg_fmt, if fmt == "zip" { "zip" } else { "tgz" });

            // cargo-binstall's `{ version }` token is present (resolves per
            // install), and the full download URL is well-formed.
            let url = binstall["overrides"][triple]["pkg-url"].as_str().unwrap();
            assert!(
                url.starts_with(
                    "https://github.com/tj-smith47/anodizer/releases/download/v{ version }/"
                ),
                "url should target the GitHub release download path with the binstall version token, got: {url}"
            );
            assert!(
                url.contains("{ version }"),
                "url must carry cargo-binstall's version token, got: {url}"
            );
        }

        // Concrete spot-checks for the two endpoints.
        assert_eq!(
            override_asset(binstall, "x86_64-unknown-linux-gnu", "9.9.9"),
            "anodizer-9.9.9-linux-amd64.tar.gz"
        );
        assert_eq!(
            override_asset(binstall, "aarch64-pc-windows-msvc", "9.9.9"),
            "anodizer-9.9.9-windows-arm64.zip"
        );

        // No stale top-level pkg-url leaks in.
        assert!(
            binstall.get("pkg-url").is_none(),
            "auto-derivation must not write a top-level pkg-url, got:\n{updated}"
        );
    }

    #[test]
    fn auto_derive_matches_real_v091_release_assets() {
        // Real-world guard: anodizer's own crate config (owner/repo/name_template/
        // tag_template from `.anodizer.yaml`) must auto-derive overrides whose
        // `pkg-url`s resolve, for a concrete version, to the EXACT asset names
        // the v0.9.1 GitHub release uploaded. A drift here is the "cargo binstall
        // 404 / source-compile" bug this whole path exists to prevent. The
        // expected strings are the literal v0.9.1 release assets, hand-written so
        // a refactor of the rendering can't move both sides in lockstep.
        let tmp = tempfile::tempdir().unwrap();
        let cargo_toml = tmp.path().join("Cargo.toml");
        std::fs::write(
            &cargo_toml,
            "[package]\nname = \"anodizer\"\nversion = \"0.9.1\"\nedition = \"2024\"\n",
        )
        .unwrap();
        // Declare the `--bin` so the build-synthesis gate sees a producing
        // default build (a no-bin crate derives no binstall targets).
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/main.rs"), "fn main() {}\n").unwrap();

        let cfg = BinstallConfig {
            enabled: Some(true),
            ..Default::default()
        };
        let mut ctx = make_ctx();
        ctx.config.project_name = "anodizer".to_string();
        ctx.template_vars_mut().set("ProjectName", "anodizer");
        gen_with_crate(
            tmp.path().to_str().unwrap(),
            anodizer_like_crate(),
            &cfg,
            &six_targets(),
            &mut ctx,
        )
        .unwrap();

        let updated = std::fs::read_to_string(&cargo_toml).unwrap();
        let doc = updated.parse::<toml_edit::DocumentMut>().unwrap();
        let binstall = &doc["package"]["metadata"]["binstall"];

        // (triple, real v0.9.1 asset name, real v0.9.1 pkg-fmt)
        let expected: &[(&str, &str, &str)] = &[
            (
                "x86_64-unknown-linux-gnu",
                "anodizer-0.9.1-linux-amd64.tar.gz",
                "tgz",
            ),
            (
                "aarch64-unknown-linux-gnu",
                "anodizer-0.9.1-linux-arm64.tar.gz",
                "tgz",
            ),
            (
                "x86_64-apple-darwin",
                "anodizer-0.9.1-darwin-amd64.tar.gz",
                "tgz",
            ),
            (
                "aarch64-apple-darwin",
                "anodizer-0.9.1-darwin-arm64.tar.gz",
                "tgz",
            ),
            (
                "x86_64-pc-windows-msvc",
                "anodizer-0.9.1-windows-amd64.zip",
                "zip",
            ),
            (
                "aarch64-pc-windows-msvc",
                "anodizer-0.9.1-windows-arm64.zip",
                "zip",
            ),
        ];

        for (triple, asset, fmt) in expected {
            let url = binstall["overrides"][*triple]["pkg-url"].as_str().unwrap();
            // The override carries cargo-binstall's `{ version }` token; resolved
            // for 0.9.1 it must equal the real release download URL byte-for-byte.
            let resolved = url.replace("{ version }", "0.9.1");
            let want =
                format!("https://github.com/tj-smith47/anodizer/releases/download/v0.9.1/{asset}");
            assert_eq!(
                resolved, want,
                "override for {triple} must resolve to the real v0.9.1 asset URL"
            );
            assert_eq!(
                binstall["overrides"][*triple]["pkg-fmt"].as_str().unwrap(),
                *fmt,
                "pkg-fmt for {triple} must match the real v0.9.1 asset format"
            );
        }
    }

    #[test]
    fn user_pkg_url_suppresses_auto_derivation() {
        let tmp = tempfile::tempdir().unwrap();
        let cargo_toml = tmp.path().join("Cargo.toml");
        std::fs::write(
            &cargo_toml,
            "[package]\nname = \"anodizer\"\nversion = \"1.0.0\"\nedition = \"2024\"\n",
        )
        .unwrap();

        let cfg = BinstallConfig {
            enabled: Some(true),
            pkg_url: Some("https://example.com/custom/anodizer-{ target }.tar.gz".to_string()),
            ..Default::default()
        };
        let mut ctx = make_ctx();
        ctx.config.project_name = "anodizer".to_string();
        ctx.template_vars_mut().set("ProjectName", "anodizer");
        gen_with_crate(
            tmp.path().to_str().unwrap(),
            anodizer_like_crate(),
            &cfg,
            &six_targets(),
            &mut ctx,
        )
        .unwrap();

        let updated = std::fs::read_to_string(&cargo_toml).unwrap();
        let doc = updated.parse::<toml_edit::DocumentMut>().unwrap();
        let binstall = &doc["package"]["metadata"]["binstall"];

        // Manual pkg-url wins; NO auto-derived overrides table is emitted.
        assert_eq!(
            binstall["pkg-url"].as_str().unwrap(),
            "https://example.com/custom/anodizer-{ target }.tar.gz"
        );
        assert!(
            binstall.get("overrides").is_none(),
            "a user pkg_url must suppress auto-derived overrides, got:\n{updated}"
        );
    }

    #[test]
    fn user_override_suppresses_auto_derivation() {
        let tmp = tempfile::tempdir().unwrap();
        let cargo_toml = tmp.path().join("Cargo.toml");
        std::fs::write(
            &cargo_toml,
            "[package]\nname = \"anodizer\"\nversion = \"1.0.0\"\nedition = \"2024\"\n",
        )
        .unwrap();

        let mut user_overrides = BTreeMap::new();
        user_overrides.insert(
            "x86_64-unknown-linux-gnu".to_string(),
            BinstallOverride {
                pkg_url: Some("https://example.com/manual-linux.tar.gz".to_string()),
                pkg_fmt: Some("tgz".to_string()),
                bin_dir: None,
            },
        );
        let cfg = BinstallConfig {
            enabled: Some(true),
            overrides: Some(user_overrides),
            ..Default::default()
        };
        let mut ctx = make_ctx();
        ctx.config.project_name = "anodizer".to_string();
        ctx.template_vars_mut().set("ProjectName", "anodizer");
        gen_with_crate(
            tmp.path().to_str().unwrap(),
            anodizer_like_crate(),
            &cfg,
            &six_targets(),
            &mut ctx,
        )
        .unwrap();

        let updated = std::fs::read_to_string(&cargo_toml).unwrap();
        let doc = updated.parse::<toml_edit::DocumentMut>().unwrap();
        let overrides = &doc["package"]["metadata"]["binstall"]["overrides"];

        // ONLY the user's single override is emitted — auto-derivation does not
        // add the other five triples.
        assert_eq!(
            overrides["x86_64-unknown-linux-gnu"]["pkg-url"]
                .as_str()
                .unwrap(),
            "https://example.com/manual-linux.tar.gz"
        );
        assert!(
            overrides.get("aarch64-apple-darwin").is_none(),
            "supplying one override must suppress auto-derivation of the rest, got:\n{updated}"
        );
    }

    #[test]
    fn auto_derive_uses_default_template_when_unset() {
        // A crate with binstall enabled but NO explicit archive name_template
        // must derive against the canonical default (single-crate) template.
        let tmp = tempfile::tempdir().unwrap();
        let cargo_toml = tmp.path().join("Cargo.toml");
        std::fs::write(
            &cargo_toml,
            "[package]\nname = \"myapp\"\nversion = \"1.0.0\"\nedition = \"2024\"\n",
        )
        .unwrap();

        // Declare the `--bin` so the build-synthesis gate sees a producing
        // default build (a no-bin crate derives no binstall targets).
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/main.rs"), "fn main() {}\n").unwrap();

        let mut crate_cfg = anodizer_like_crate();
        crate_cfg.name = "myapp".to_string();
        // Archive with formats but no name_template.
        crate_cfg.archives = ArchivesConfig::Configs(vec![ArchiveConfig {
            formats: Some(vec!["tar.gz".to_string()]),
            ..Default::default()
        }]);

        let cfg = BinstallConfig {
            enabled: Some(true),
            ..Default::default()
        };
        let mut ctx = make_ctx();
        gen_with_crate(
            tmp.path().to_str().unwrap(),
            crate_cfg,
            &cfg,
            &["x86_64-unknown-linux-gnu".to_string()],
            &mut ctx,
        )
        .unwrap();

        let updated = std::fs::read_to_string(&cargo_toml).unwrap();
        let doc = updated.parse::<toml_edit::DocumentMut>().unwrap();
        let binstall = &doc["package"]["metadata"]["binstall"];
        // Default template → `myapp_1.0.0_linux_amd64.tar.gz`.
        assert_eq!(
            override_asset(binstall, "x86_64-unknown-linux-gnu", "1.0.0"),
            "myapp_1.0.0_linux_amd64.tar.gz"
        );
    }

    #[test]
    fn auto_derive_noops_without_release_repo() {
        // No release repo → no download URL can be built → no overrides.
        let tmp = tempfile::tempdir().unwrap();
        let cargo_toml = tmp.path().join("Cargo.toml");
        std::fs::write(
            &cargo_toml,
            "[package]\nname = \"myapp\"\nversion = \"1.0.0\"\nedition = \"2024\"\n",
        )
        .unwrap();

        let mut crate_cfg = anodizer_like_crate();
        crate_cfg.name = "myapp".to_string();
        crate_cfg.release = None;

        let cfg = BinstallConfig {
            enabled: Some(true),
            ..Default::default()
        };
        let mut ctx = make_ctx();
        gen_with_crate(
            tmp.path().to_str().unwrap(),
            crate_cfg,
            &cfg,
            &six_targets(),
            &mut ctx,
        )
        .unwrap();

        let updated = std::fs::read_to_string(&cargo_toml).unwrap();
        let doc = updated.parse::<toml_edit::DocumentMut>().unwrap();
        let binstall = &doc["package"]["metadata"]["binstall"];
        assert!(
            binstall.get("overrides").is_none(),
            "no release repo should mean no auto-derived overrides, got:\n{updated}"
        );
    }

    // normalize_binstall_to_table

    #[test]
    fn normalize_inserts_empty_table_when_binstall_absent() {
        let mut metadata = toml_edit::Table::new();
        normalize_binstall_to_table(&mut metadata).unwrap();
        let binstall = metadata.get("binstall").expect("binstall inserted");
        assert!(binstall.is_table(), "must be a header table");
        assert!(
            binstall.as_table().unwrap().is_empty(),
            "freshly-inserted binstall table must be empty"
        );
    }

    #[test]
    fn normalize_leaves_existing_header_table_untouched() {
        let mut metadata = toml_edit::Table::new();
        let mut existing = toml_edit::Table::new();
        existing.insert("pkg-url", toml_edit::value("https://example/x"));
        metadata.insert("binstall", toml_edit::Item::Table(existing));
        normalize_binstall_to_table(&mut metadata).unwrap();
        assert_eq!(
            metadata["binstall"]["pkg-url"].as_str(),
            Some("https://example/x"),
            "an existing header table must be preserved verbatim"
        );
    }

    #[test]
    fn normalize_converts_inline_table_preserving_keys() {
        // `binstall = { pkg-url = "…", custom = "keep" }` → header table with
        // every key carried over (including the user-authored `custom`).
        let doc: toml_edit::DocumentMut = r#"[package.metadata]
binstall = { pkg-url = "https://example/x", custom = "keep" }
"#
        .parse()
        .unwrap();
        let mut metadata = doc["package"]["metadata"].as_table().unwrap().clone();
        normalize_binstall_to_table(&mut metadata).unwrap();
        let binstall = metadata["binstall"].as_table().expect("now a header table");
        assert_eq!(binstall["pkg-url"].as_str(), Some("https://example/x"));
        assert_eq!(
            binstall["custom"].as_str(),
            Some("keep"),
            "user-authored inline keys must survive the conversion"
        );
    }

    #[test]
    fn normalize_errors_on_non_table_binstall() {
        // A scalar `binstall = "oops"` is neither a table nor an inline table.
        let mut metadata = toml_edit::Table::new();
        metadata.insert("binstall", toml_edit::value("oops"));
        assert!(
            normalize_binstall_to_table(&mut metadata).is_err(),
            "a malformed scalar binstall must error, not silently pass"
        );
    }

    // set_or_remove_str

    #[test]
    fn set_or_remove_str_sets_and_removes() {
        let mut table = toml_edit::Table::new();
        set_or_remove_str(&mut table, "k", Some("v"));
        assert_eq!(table["k"].as_str(), Some("v"));
        // A `None` value removes a now-unset key while leaving siblings intact.
        table.insert("sibling", toml_edit::value("keep"));
        set_or_remove_str(&mut table, "k", None);
        assert!(table.get("k").is_none(), "None must remove the key");
        assert_eq!(
            table["sibling"].as_str(),
            Some("keep"),
            "removing one key must not disturb siblings"
        );
    }

    // render_overrides / render_overrides_map

    #[test]
    fn render_overrides_none_when_unset_or_empty() {
        let ctx = make_ctx();
        let cfg = BinstallConfig {
            overrides: None,
            ..Default::default()
        };
        assert!(
            render_overrides(&cfg, &ctx).unwrap().is_none(),
            "no overrides configured → None"
        );
        let cfg_empty = BinstallConfig {
            overrides: Some(BTreeMap::new()),
            ..Default::default()
        };
        assert!(
            render_overrides(&cfg_empty, &ctx).unwrap().is_none(),
            "an empty overrides map → None"
        );
    }

    #[test]
    fn render_overrides_map_empty_is_none() {
        let ctx = make_ctx();
        let empty: BTreeMap<String, BinstallOverride> = BTreeMap::new();
        assert!(
            render_overrides_map(&empty, &ctx).unwrap().is_none(),
            "an empty map renders to None, never an empty table"
        );
    }

    // variant-aware config-time derivation

    /// A crate whose builds carry per-target env, against the DEFAULT archive
    /// name template, so the derived names exercise the `Amd64` suffix clause.
    fn tuned_crate(env: HashMap<String, HashMap<String, String>>) -> CrateConfig {
        CrateConfig {
            name: "myapp".to_string(),
            builds: Some(vec![BuildConfig {
                binary: Some("myapp".to_string()),
                targets: Some(vec![
                    "x86_64-unknown-linux-gnu".to_string(),
                    "aarch64-unknown-linux-gnu".to_string(),
                    "x86_64-apple-darwin".to_string(),
                ]),
                env: Some(env),
                ..Default::default()
            }]),
            archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                formats: Some(vec!["tar.gz".to_string()]),
                ..Default::default()
            }]),
            ..Default::default()
        }
    }

    /// A `builds:` entry that declares no `binary:` still compiles the crate's
    /// own `[[bin]]`, so a `{{ .Binary }}` name_template must derive the name
    /// the archive stage writes. An empty binding renders an asset the release
    /// never uploads — the derived-`pkg_url` 404 class.
    #[test]
    fn binary_defaults_to_the_crate_name_when_no_build_declares_one() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("Cargo.toml"),
            "[package]\nname = \"myapp\"\nversion = \"1.0.0\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(tmp.path().join("src")).unwrap();
        std::fs::write(tmp.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        let crate_cfg = CrateConfig {
            name: "myapp".to_string(),
            path: tmp.path().to_string_lossy().into_owned(),
            builds: Some(vec![BuildConfig {
                id: Some("only".to_string()),
                targets: Some(vec!["x86_64-unknown-linux-gnu".to_string()]),
                ..Default::default()
            }]),
            archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                id: Some("default".to_string()),
                name_template: Some("{{ Binary }}-{{ Version }}-{{ Os }}-{{ Arch }}".to_string()),
                formats: Some(vec!["tar.gz".to_string()]),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let mut ctx = make_ctx();
        let assets = crate_archive_asset_names(&crate_cfg, &[], &mut ctx)
            .unwrap()
            .expect("binstallable archive with targets derives names");
        assert_eq!(
            assets["x86_64-unknown-linux-gnu"].asset_name,
            "myapp-1.0.0-linux-amd64.tar.gz"
        );
    }

    /// A crate shipping two binaries names each archive after the build that
    /// archive's `ids:` filter selects — the producer packs exactly those
    /// binaries and names the asset after the first of them. Deriving the
    /// first PLANNED build instead publishes a `pkg_url` for an asset the
    /// release never uploaded (the 404 class).
    #[test]
    fn two_binary_crate_with_archive_ids_derives_the_selected_binary() {
        let crate_cfg = CrateConfig {
            name: "myapp".to_string(),
            builds: Some(vec![
                BuildConfig {
                    id: Some("alpha".to_string()),
                    binary: Some("alpha".to_string()),
                    targets: Some(vec!["x86_64-unknown-linux-gnu".to_string()]),
                    ..Default::default()
                },
                BuildConfig {
                    id: Some("beta".to_string()),
                    binary: Some("beta".to_string()),
                    targets: Some(vec!["x86_64-unknown-linux-gnu".to_string()]),
                    ..Default::default()
                },
            ]),
            archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                id: Some("default".to_string()),
                ids: Some(vec!["beta".to_string()]),
                name_template: Some("{{ Binary }}-{{ Version }}-{{ Os }}-{{ Arch }}".to_string()),
                formats: Some(vec!["tar.gz".to_string()]),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let mut ctx = make_ctx();
        let assets = crate_archive_asset_names(&crate_cfg, &[], &mut ctx)
            .unwrap()
            .expect("binstallable archive with targets derives names");
        assert_eq!(
            assets["x86_64-unknown-linux-gnu"].asset_name,
            "beta-1.0.0-linux-amd64.tar.gz"
        );
    }

    /// A build entry named after the binary it compiles, restricted to
    /// `targets`.
    fn build_for(binary: &str, targets: &[&str]) -> BuildConfig {
        BuildConfig {
            id: Some(binary.to_string()),
            binary: Some(binary.to_string()),
            targets: Some(targets.iter().map(|t| (*t).to_string()).collect()),
            ..Default::default()
        }
    }

    /// A crate whose single archive names every asset after the binary it
    /// packs, so each derived name says which build the derivation selected.
    fn binary_named_crate(
        builds: Vec<BuildConfig>,
        ids: Option<Vec<String>>,
        binaries: Option<Vec<String>>,
    ) -> CrateConfig {
        CrateConfig {
            name: "myapp".to_string(),
            builds: Some(builds),
            archives: ArchivesConfig::Configs(vec![ArchiveConfig {
                id: Some("default".to_string()),
                ids,
                binaries,
                name_template: Some("{{ Binary }}-{{ Version }}-{{ Os }}-{{ Arch }}".to_string()),
                formats: Some(vec!["tar.gz".to_string()]),
                ..Default::default()
            }]),
            ..Default::default()
        }
    }

    /// The derived asset names of a crate config, keyed by target — either a
    /// [`binary_named_crate`] shape or a hand-built [`CrateConfig`].
    fn derived_names(crate_cfg: &CrateConfig) -> BTreeMap<String, String> {
        let mut ctx = make_ctx();
        crate_archive_asset_names(crate_cfg, &[], &mut ctx)
            .unwrap()
            .expect("binstallable archive with targets derives names")
            .into_iter()
            .map(|(target, asset)| (target, asset.asset_name))
            .collect()
    }

    /// A crate whose builds split by platform packs a DIFFERENT binary on each
    /// target, because the archive stage groups its binaries by target before
    /// naming the asset after the first of them. Deriving one binary for the
    /// whole crate publishes a `pkg_url` for an asset the release never
    /// uploaded on every target but one (the 404 class).
    #[test]
    fn a_per_target_build_split_derives_each_targets_own_binary() {
        let names = derived_names(&binary_named_crate(
            vec![
                build_for("alpha", &["aarch64-apple-darwin"]),
                build_for("beta", &["x86_64-unknown-linux-gnu"]),
            ],
            None,
            None,
        ));
        assert_eq!(
            names["aarch64-apple-darwin"],
            "alpha-1.0.0-darwin-arm64.tar.gz"
        );
        assert_eq!(
            names["x86_64-unknown-linux-gnu"],
            "beta-1.0.0-linux-amd64.tar.gz"
        );
    }

    /// An archive's `binaries:` allow-list drops every binary it does not
    /// name, so the asset is named after the first SURVIVOR — even when no
    /// `ids:` filter and no per-target split narrowed anything.
    #[test]
    fn an_archive_binaries_allow_list_narrows_the_derived_binary() {
        let names = derived_names(&binary_named_crate(
            vec![
                build_for("alpha", &["x86_64-unknown-linux-gnu"]),
                build_for("beta", &["x86_64-unknown-linux-gnu"]),
            ],
            None,
            Some(vec!["beta".to_string()]),
        ));
        assert_eq!(
            names["x86_64-unknown-linux-gnu"],
            "beta-1.0.0-linux-amd64.tar.gz"
        );
    }

    /// A `skip: true` build compiles nothing, so the archive stage never packs
    /// its binary and the derivation must not name the release after it.
    #[test]
    fn a_skipped_build_is_not_a_derivation_candidate() {
        let mut alpha = build_for("alpha", &["x86_64-unknown-linux-gnu"]);
        alpha.skip = Some(crate::config::StringOrBool::Bool(true));
        let names = derived_names(&binary_named_crate(
            vec![alpha, build_for("beta", &["x86_64-unknown-linux-gnu"])],
            None,
            None,
        ));
        assert_eq!(
            names["x86_64-unknown-linux-gnu"],
            "beta-1.0.0-linux-amd64.tar.gz"
        );
    }

    /// A `binary:` that is itself a template becomes the build's id, and the
    /// build stage renders it before stamping it on the artifact the archive's
    /// `ids:` filter then matches. Comparing the raw template here selects no
    /// build at all, and the derived name silently falls back to the crate
    /// name — a name the release never uploads.
    #[test]
    fn a_binary_fallback_id_is_rendered_before_matching_an_archive_id() {
        let templated = BuildConfig {
            binary: Some("{{ ProjectName }}-cli".to_string()),
            targets: Some(vec!["x86_64-unknown-linux-gnu".to_string()]),
            ..Default::default()
        };
        let names = derived_names(&binary_named_crate(
            vec![templated, build_for("other", &["x86_64-unknown-linux-gnu"])],
            Some(vec!["myapp-cli".to_string()]),
            None,
        ));
        assert_eq!(
            names["x86_64-unknown-linux-gnu"],
            "myapp-cli-1.0.0-linux-amd64.tar.gz"
        );
    }

    /// The archive stage packs no binaries into a `meta: true` entry and binds
    /// an EMPTY `Binary` while naming it, so it can never be the archive a
    /// derived download URL points at — even when its format looks
    /// binstallable and it is listed first.
    #[test]
    fn a_meta_archive_is_not_chosen_as_the_binstallable_one() {
        let krate = CrateConfig {
            name: "myapp".to_string(),
            builds: Some(vec![build_for("solo", &["x86_64-unknown-linux-gnu"])]),
            archives: ArchivesConfig::Configs(vec![
                ArchiveConfig {
                    id: Some("docs".to_string()),
                    meta: Some(true),
                    name_template: Some("{{ ProjectName }}-meta-{{ Version }}".to_string()),
                    formats: Some(vec!["tar.gz".to_string()]),
                    ..Default::default()
                },
                ArchiveConfig {
                    id: Some("default".to_string()),
                    name_template: Some(
                        "{{ Binary }}-{{ Version }}-{{ Os }}-{{ Arch }}".to_string(),
                    ),
                    formats: Some(vec!["tar.gz".to_string()]),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let names = derived_names(&krate);
        assert_eq!(
            names["x86_64-unknown-linux-gnu"],
            "solo-1.0.0-linux-amd64.tar.gz"
        );
        // The exclusion governs the fallback too: a crate whose archives are
        // ALL meta ships no binary asset, so it derives no names at all rather
        // than settling for the meta entry.
        let mut all_meta = krate.clone();
        if let ArchivesConfig::Configs(configs) = &mut all_meta.archives {
            configs.retain(|a| a.meta.unwrap_or(false));
        }
        assert!(
            crate_archive_asset_names(&all_meta, &[], &mut make_ctx())
                .unwrap()
                .is_none()
        );
    }

    /// A triple whose only build is skipped releases no archive, so it must
    /// leave the derived map entirely. Keeping it there emits a `pkg_url` and
    /// an installer arm for an asset the release never uploads — and, with no
    /// surviving build to name it after, one that falls back to the crate name.
    #[test]
    fn a_skipped_builds_triple_is_not_a_derived_target() {
        let mut alpha = build_for("alpha", &["x86_64-unknown-linux-gnu"]);
        alpha.skip = Some(crate::config::StringOrBool::Bool(true));
        let names = derived_names(&binary_named_crate(
            vec![alpha, build_for("beta", &["aarch64-apple-darwin"])],
            None,
            None,
        ));
        assert_eq!(
            names.keys().cloned().collect::<Vec<_>>(),
            vec!["aarch64-apple-darwin".to_string()]
        );
    }

    /// A `binary:` that is itself a template resolves per target in the build
    /// stage, which seeds `Os`/`Arch`/`Target` before rendering it. Rendering
    /// it here against the previous target's values derives one name and
    /// produces another — the broken-download class this check exists to close.
    #[test]
    fn a_templated_binary_name_derives_each_targets_own_value() {
        let templated = BuildConfig {
            binary: Some("{{ Os }}-cli".to_string()),
            targets: Some(vec![
                "x86_64-unknown-linux-gnu".to_string(),
                "aarch64-apple-darwin".to_string(),
            ]),
            ..Default::default()
        };
        let names = derived_names(&binary_named_crate(vec![templated], None, None));
        assert_eq!(
            names["x86_64-unknown-linux-gnu"],
            "linux-cli-1.0.0-linux-amd64.tar.gz"
        );
        assert_eq!(
            names["aarch64-apple-darwin"],
            "darwin-cli-1.0.0-darwin-arm64.tar.gz"
        );
    }

    /// The common case must not move: one build packed on every target derives
    /// the SAME binary name on each, because nothing narrowed the candidates.
    #[test]
    fn a_single_build_crate_derives_one_unchanged_binary_name() {
        let names = derived_names(&binary_named_crate(
            vec![build_for(
                "solo",
                &["x86_64-unknown-linux-gnu", "aarch64-apple-darwin"],
            )],
            None,
            None,
        ));
        assert_eq!(
            names["x86_64-unknown-linux-gnu"],
            "solo-1.0.0-linux-amd64.tar.gz"
        );
        assert_eq!(
            names["aarch64-apple-darwin"],
            "solo-1.0.0-darwin-arm64.tar.gz"
        );
    }

    /// A v3-tuned build (`RUSTFLAGS -Ctarget-cpu=x86-64-v3` in the per-target
    /// build env) must derive the SAME `amd64v3` asset name the archive stage
    /// uploads for that group — with zero manual overrides. Targets without
    /// the tuning env (the darwin amd64 build here) keep the baseline
    /// suffix-free name, proving the variant is keyed per target, not
    /// per crate.
    #[test]
    fn asset_names_carry_config_declared_amd64_variant() {
        let mut env = HashMap::new();
        env.insert(
            "x86_64-unknown-linux-gnu".to_string(),
            HashMap::from([(
                "RUSTFLAGS".to_string(),
                "-Ctarget-cpu=x86-64-v3".to_string(),
            )]),
        );
        let crate_cfg = tuned_crate(env);
        let mut ctx = make_ctx();
        let assets = crate_archive_asset_names(&crate_cfg, &[], &mut ctx)
            .unwrap()
            .expect("binstallable archive with targets derives names");
        assert_eq!(
            assets["x86_64-unknown-linux-gnu"].asset_name, "myapp_1.0.0_linux_amd64v3.tar.gz",
            "tuned target must carry the micro-arch suffix"
        );
        assert_eq!(
            assets["aarch64-unknown-linux-gnu"].asset_name,
            "myapp_1.0.0_linux_arm64.tar.gz"
        );
        assert_eq!(
            assets["x86_64-apple-darwin"].asset_name, "myapp_1.0.0_darwin_amd64.tar.gz",
            "untuned amd64 target stays on the baseline name"
        );
    }

    /// A per-target RUSTFLAGS templated on the planner-seeded `Os` var must
    /// derive the right level for EVERY target of the loop. The regression
    /// shape: without per-target seeding inside the projection, target 1
    /// (linux) rendered with no `Os` at all (raw fallback → baseline) and
    /// target 2 (darwin) rendered with target 1's STALE `Os` (silently the
    /// wrong target's level).
    #[test]
    fn os_templated_tuning_env_derives_per_target_levels_across_the_loop() {
        let mut env = HashMap::new();
        env.insert(
            "x86_64-*".to_string(),
            HashMap::from([(
                "RUSTFLAGS".to_string(),
                "{% if Os == \"darwin\" %}-Ctarget-cpu=x86-64-v2\
                 {% else %}-Ctarget-cpu=x86-64-v3{% endif %}"
                    .to_string(),
            )]),
        );
        let crate_cfg = tuned_crate(env);
        let mut ctx = make_ctx();
        let assets = crate_archive_asset_names(&crate_cfg, &[], &mut ctx)
            .unwrap()
            .expect("binstallable archive with targets derives names");
        assert_eq!(
            assets["x86_64-unknown-linux-gnu"].asset_name, "myapp_1.0.0_linux_amd64v3.tar.gz",
            "first target must render the env with ITS OWN Os seeded"
        );
        assert_eq!(
            assets["x86_64-apple-darwin"].asset_name, "myapp_1.0.0_darwin_amd64v2.tar.gz",
            "second target must not render with the first target's stale Os"
        );
        assert_eq!(
            assets["aarch64-unknown-linux-gnu"].asset_name,
            "myapp_1.0.0_linux_arm64.tar.gz"
        );
    }

    /// A build env whose RUSTFLAGS cannot be rendered at config time (an
    /// undefined build-time-only variable) must NOT invent a variant: the
    /// derivation falls back to the baseline name and the snapshot
    /// emission cross-check remains the loud backstop.
    #[test]
    fn asset_names_fall_back_to_baseline_when_env_defeats_config_render() {
        let mut env = HashMap::new();
        env.insert(
            "x86_64-unknown-linux-gnu".to_string(),
            HashMap::from([(
                "RUSTFLAGS".to_string(),
                "{{ BuildTimeOnlyVar }}".to_string(),
            )]),
        );
        let crate_cfg = tuned_crate(env);
        let mut ctx = make_ctx();
        let assets = crate_archive_asset_names(&crate_cfg, &[], &mut ctx)
            .unwrap()
            .expect("derivation still resolves");
        assert_eq!(
            assets["x86_64-unknown-linux-gnu"].asset_name, "myapp_1.0.0_linux_amd64.tar.gz",
            "unrenderable env derives no variant (baseline name)"
        );
    }

    /// Deriving the variant must not leak the build-env cascade into the
    /// caller's template env: `{{ .Env.KEY }}` seen by later renders is the
    /// value from BEFORE the derivation.
    #[test]
    fn variant_derivation_does_not_leak_build_env_into_ctx() {
        let mut env = HashMap::new();
        env.insert(
            "x86_64-unknown-linux-gnu".to_string(),
            HashMap::from([
                (
                    "RUSTFLAGS".to_string(),
                    "-Ctarget-cpu=x86-64-v2".to_string(),
                ),
                ("MY_BUILD_KEY".to_string(), "leaky".to_string()),
            ]),
        );
        let crate_cfg = tuned_crate(env);
        let mut ctx = make_ctx();
        ctx.template_vars_mut().set_env("RUSTFLAGS", "prior-value");
        let before_keys = ctx.template_vars().all_env().len();
        let assets = crate_archive_asset_names(&crate_cfg, &[], &mut ctx)
            .unwrap()
            .unwrap();
        assert_eq!(
            assets["x86_64-unknown-linux-gnu"].asset_name,
            "myapp_1.0.0_linux_amd64v2.tar.gz"
        );
        assert_eq!(
            ctx.template_vars().all_env().get("RUSTFLAGS").unwrap(),
            "prior-value",
            "the caller's prior env value must be restored after the cascade"
        );
        assert!(
            !ctx.template_vars().all_env().contains_key("MY_BUILD_KEY"),
            "cascade-only keys must be removed after derivation"
        );
        assert_eq!(ctx.template_vars().all_env().len(), before_keys);
    }

    /// An empty `release.tag` renders to an empty tag, and a `pkg_url` missing
    /// its release segment 404s for every cargo-binstall user. Bail loudly at
    /// generation time rather than shipping a metadata block that cannot work.
    #[test]
    fn an_empty_release_tag_bails_instead_of_emitting_a_tagless_pkg_url() {
        let mut ctx = make_ctx();
        let crate_cfg = CrateConfig {
            name: "myapp".to_string(),
            path: ".".to_string(),
            release: Some(ReleaseConfig {
                tag: Some(String::new()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let err = render_tag_with_version_token(&crate_cfg, &mut ctx, sentinel_version_vars())
            .expect_err("an empty release tag template must bail")
            .to_string();
        assert_eq!(
            err,
            format!(
                "binstall: the release tag for crate 'myapp' is empty, so the \
                 generated `pkg_url` would omit the release and 404 for every \
                 user. {}",
                crate::release_tag::EMPTY_RELEASE_TAG_HELP
            ),
        );
    }
}
