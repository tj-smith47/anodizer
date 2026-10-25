use super::*;

/// Artifact kind per nfpm packager format: `msix` is a Windows app package
/// and rides the same `Installer` kind as MSI/NSIS outputs (checksummed,
/// signed, released); everything else is a Linux package.
pub(crate) fn artifact_kind_for_format(format: &str) -> ArtifactKind {
    if format == "msix" {
        ArtifactKind::Installer
    } else {
        ArtifactKind::LinuxPackage
    }
}

/// Return the file extension for a given nfpm packager format.
pub(crate) fn format_extension(format: &str) -> &str {
    match format {
        "deb" => ".deb",
        // Termux keeps the full format as the extension so Termux repos can
        // tell the file apart from a plain deb.
        "termux.deb" => ".termux.deb",
        "rpm" => ".rpm",
        "apk" => ".apk",
        "archlinux" => ".pkg.tar.zst",
        "ipk" => ".ipk",
        "msix" => ".msix",
        _ => "",
    }
}

/// Emit a Debian `lintian` override file and inject the matching content
/// entry into the rendered nfpm config, then clear the now-orphaned
/// `lintian_overrides:` field so the YAML output stays clean.
///
/// Lintian-override setup.
/// writes a file to `<dist>/<format>/<package>_<arch>/lintian` whose body
/// is one `<package>: <override>` line per entry in `deb.lintian_overrides`,
/// then appends a `Content` mapping that path into the package at
/// `/usr/share/lintian/overrides/<package>` (mode 0644, packager-scoped to
/// `"deb"`). Anodizer previously parsed `deb.lintian_overrides` into a YAML
/// key but `nfpm` itself does not consume that key, so the override file
/// was silently dropped from the resulting `.deb` / `termux.deb`.
///
/// This helper performs the file emission and content injection in
/// emitted in lockstep. When `dry_run` is true the on-disk write is skipped
/// (the content entry is still injected so the generated YAML reflects
/// what would ship). The helper is a no-op for non-deb formats and for
/// configs where `lintian_overrides` is unset / empty.
///
/// Returns an error only when the on-disk write fails — a configured
/// override list always reaches the `contents:` array.
pub(crate) fn setup_lintian_overrides(
    rendered_cfg: &mut anodizer_core::config::NfpmConfig,
    format: &str,
    pkg_name: &str,
    arch: &str,
    dist: &std::path::Path,
    dry_run: bool,
) -> Result<()> {
    if format != "deb" && format != "termux.deb" {
        return Ok(());
    }
    // A non-empty list under `overrides.<format>.deb.lintian_overrides` replaces
    // the top-level one; an absent or empty one leaves the top-level in force.
    // Both are taken out of the rendered config: nfpm has no such key.
    let top_level = rendered_cfg
        .deb
        .as_mut()
        .and_then(|deb_cfg| deb_cfg.lintian_overrides.take());
    let per_format = take_per_format_lintian_overrides(rendered_cfg, format)?;
    let Some(overrides) = per_format
        .filter(|list| !list.is_empty())
        .or(top_level)
        .filter(|list| !list.is_empty())
    else {
        return Ok(());
    };

    let pkg_dir = dist.join(format).join(format!("{pkg_name}_{arch}"));
    let lintian_path = pkg_dir.join("lintian");
    if !dry_run {
        fs::create_dir_all(&pkg_dir).with_context(|| {
            format!(
                "nfpm lintian: create dir {}",
                anodizer_core::path_util::display_path(&pkg_dir)
            )
        })?;
        let body: String = overrides
            .iter()
            .map(|ov| format!("{pkg_name}: {ov}"))
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&lintian_path, body).with_context(|| {
            format!(
                "nfpm lintian: write {}",
                anodizer_core::path_util::display_path(&lintian_path)
            )
        })?;
    }

    let entry = anodizer_core::config::NfpmContent {
        src: lintian_path.to_string_lossy().into_owned(),
        dst: format!("/usr/share/lintian/overrides/{pkg_name}"),
        content_type: None,
        file_info: Some(anodizer_core::config::NfpmFileInfo {
            owner: None,
            group: None,
            mode: Some(anodizer_core::config::StringOrU32(0o644)),
            mtime: None,
        }),
        packager: Some("deb".to_string()),
        expand: None,
    };
    rendered_cfg
        .contents
        .get_or_insert_with(Vec::new)
        .push(entry);
    Ok(())
}

/// Remove `overrides.<format>.deb.lintian_overrides` from the rendered config
/// and return it. A map the removal leaves empty is dropped, `deb` first and
/// then the `<format>` map holding it, so nfpm is handed only the overrides
/// the user wrote for it.
fn take_per_format_lintian_overrides(
    rendered_cfg: &mut anodizer_core::config::NfpmConfig,
    format: &str,
) -> Result<Option<Vec<String>>> {
    let Some(deb) = rendered_cfg
        .overrides
        .as_mut()
        .and_then(|m| m.get_mut(format))
        .and_then(|v| v.get_mut("deb"))
        .and_then(|v| v.as_object_mut())
    else {
        return Ok(None);
    };
    let Some(value) = deb.remove("lintian_overrides") else {
        return Ok(None);
    };
    if deb.is_empty()
        && let Some(overrides) = rendered_cfg.overrides.as_mut()
    {
        let fmt_now_empty = overrides
            .get_mut(format)
            .and_then(|v| v.as_object_mut())
            .map(|fmt| {
                fmt.remove("deb");
                fmt.is_empty()
            });
        if fmt_now_empty == Some(true) {
            overrides.remove(format);
        }
    }
    let list: Vec<String> = serde_json::from_value(value).with_context(|| {
        format!("nfpm: `overrides.{format}.deb.lintian_overrides` must be a list of strings")
    })?;
    Ok(Some(list))
}

// Private helpers — sliced out of `run` to keep the body navigable.

pub(crate) fn validate_unique_config_ids(
    crates: &[anodizer_core::config::CrateConfig],
) -> Result<()> {
    // An unset `id` is `default` within its own crate: two crates each with
    // one unnamed config are two packages, not a collision. An explicit id is
    // unique across every crate, and `default` is taken wherever a config
    // leaves its id unset.
    let unnamed_in = crates
        .iter()
        .find(|k| k.nfpms.iter().flatten().any(|cfg| cfg.id.is_none()))
        .map(|k| k.name.as_str());
    let mut explicit: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    for krate in crates {
        let mut unnamed = 0usize;
        for cfg in krate.nfpms.iter().flatten() {
            match cfg.id.as_deref() {
                Some(id) => {
                    if id == "default"
                        && let Some(other) = unnamed_in
                    {
                        bail!(
                            "nfpm: crate '{}' names an nfpm config id 'default', which \
                             crate '{other}' gives its config without an `id`; give it another `id`",
                            krate.name
                        );
                    }
                    if let Some(first) = explicit.insert(id, &krate.name) {
                        if first == krate.name {
                            bail!(
                                "nfpm: crate '{first}' has more than one nfpm config with \
                                 id '{id}'; give each a distinct `id`"
                            );
                        }
                        bail!(
                            "nfpm: duplicate config ID '{id}' (crates '{first}' and '{}'); \
                             give each nfpm config a distinct `id`",
                            krate.name
                        );
                    }
                }
                None => {
                    unnamed += 1;
                    if unnamed > 1 {
                        bail!(
                            "nfpm: crate '{}' has more than one nfpm config without an `id`; \
                             give each a distinct `id`",
                            krate.name
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

/// Evaluate per-config skip predicates (`if`, empty `formats`).
///
/// Returns `Ok(true)` when the caller should `continue` (skip this config),
/// `Ok(false)` to proceed. The deb/apk maintainer requirement is enforced
/// later, per-format, in [`require_deb_apk_maintainer`] — only once the
/// Cargo-derived fallback has been applied and the format is known, so a
/// derivable maintainer or an rpm-only build doesn't trip it.
pub(crate) fn should_skip_nfpm_config(
    ctx: &mut Context,
    nfpm_cfg: &anodizer_core::config::NfpmConfig,
    entry: usize,
    crate_name: &str,
    nfpm_id_for_log: &str,
    log: &anodizer_core::log::StageLogger,
) -> Result<bool> {
    if !anodizer_core::entry_gate::crate_entry_runs(
        ctx,
        log,
        "nfpm",
        &anodizer_core::entry_gate::entry_key("nfpms", entry),
        crate_name,
        None,
        nfpm_cfg.if_condition.as_deref(),
        |t| ctx.render_template(t),
    )? {
        return Ok(true);
    }

    if nfpm_cfg.formats.is_empty() {
        ctx.strict_guard(
            log,
            &format!(
                "skipped nfpm config '{}' — no output formats configured",
                nfpm_id_for_log
            ),
        )?;
        return Ok(true);
    }

    Ok(false)
}

/// Returns `true` when a packaging format requires a non-empty `Maintainer`
/// to be installable. The deb family carries a mandatory `Maintainer` control
/// field:
///
/// - `deb` / `termux.deb` — Debian Policy 5.3 makes `Maintainer` mandatory;
///   lintian rejects an empty field and apt renders the package as "unknown".
/// - `apk` — Alpine's `APKINDEX` carries the maintainer the same way.
/// - `ipk` — the opkg control file is deb-derived and carries a `Maintainer`
///   line; nfpm warns and substitutes a placeholder when it is unset, so an
///   ipk with no maintainer ships incomplete metadata just like its deb sibling.
///
/// `rpm` and `archlinux` tolerate a missing packager differently (rpm's
/// `Packager` tag is optional; an Arch `.PKGINFO` has no required maintainer),
/// so they are not gated.
fn format_requires_maintainer(format: &str) -> bool {
    matches!(format, "deb" | "termux.deb" | "apk" | "ipk")
}

/// Resolve the effective maintainer for a crate's nfpm config: the explicit
/// `nfpm.maintainer`, else the first Cargo `authors` entry (via
/// `meta_first_maintainer_for`). Returns the trimmed value, or `None` when
/// neither source supplies one.
///
/// Mirrors the derivation order in [`render_nfpm_config_fields`] so the
/// pre-flight check and the rendered YAML agree on what the maintainer is.
fn resolve_effective_maintainer<'a>(
    config: &'a anodizer_core::config::Config,
    nfpm_cfg: &'a anodizer_core::config::NfpmConfig,
    crate_name: &str,
) -> Option<&'a str> {
    nfpm_cfg
        .maintainer
        .as_deref()
        .or_else(|| config.meta_first_maintainer_for(crate_name))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Hard-fail when a deb-family package (`deb`/`termux.deb`/`apk`/`ipk`) is
/// being built but no maintainer can be resolved — neither from
/// `nfpm.maintainer` nor a derivable Cargo `authors` entry. These formats all
/// carry a mandatory `Maintainer` control field; an empty one ships incomplete
/// metadata the repository index marks "unknown", so shipping it is a release
/// defect, not a warning. Scoped via [`format_requires_maintainer`]: an
/// rpm-only or archlinux-only build still succeeds.
///
/// nfpm's msix packager hard-requires `publisher`, `properties.logo`, and at
/// least one application with `id` + `executable`, rejecting the package at
/// pack time otherwise; failing here, before any packaging work, turns those
/// mid-run errors into actionable config diagnostics. An absent
/// `applications:` list is fine — anodizer derives one per packaged binary —
/// but an explicitly-supplied entry must be complete.
pub(crate) fn require_msix_essentials(
    nfpm_cfg: &anodizer_core::config::NfpmConfig,
    crate_name: &str,
    format: &str,
) -> Result<()> {
    if format != "msix" {
        return Ok(());
    }
    let id = nfpm_cfg.id.as_deref().unwrap_or("default");
    let msix = nfpm_cfg.msix.as_ref();
    let publisher = msix
        .and_then(|m| m.publisher.as_deref())
        .map(str::trim)
        .unwrap_or("");
    if publisher.is_empty() {
        bail!(
            "nfpm config '{id}' builds an 'msix' package for crate '{crate_name}' but \
             `msix.publisher` is empty — nfpm requires the publisher identity (it must \
             match the signing certificate subject). Set `msix.publisher` \
             (e.g. `publisher: \"CN=My Company, O=My Company, C=US\"`)."
        );
    }
    let logo = msix
        .and_then(|m| m.properties.as_ref())
        .and_then(|p| p.logo.as_deref())
        .map(str::trim)
        .unwrap_or("");
    if logo.is_empty() {
        bail!(
            "nfpm config '{id}' builds an 'msix' package for crate '{crate_name}' but \
             `msix.properties.logo` is empty — nfpm requires a logo image for MSIX packages \
             and rejects the package without one. Set `msix.properties.logo` to a path to a \
             PNG (e.g. `logo: assets/logo.png`)."
        );
    }
    if let Some(apps) = msix.and_then(|m| m.applications.as_ref()) {
        for (i, app) in apps.iter().enumerate() {
            let missing = if app.id.as_deref().map(str::trim).unwrap_or("").is_empty() {
                Some("id")
            } else if app
                .executable
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
            {
                Some("executable")
            } else {
                None
            };
            if let Some(field) = missing {
                bail!(
                    "nfpm config '{id}' builds an 'msix' package for crate '{crate_name}' but \
                     `msix.applications[{i}].{field}` is empty — nfpm requires every \
                     application to declare both `id` and `executable`. Fill in the field, or \
                     omit `msix.applications` entirely to let anodizer derive one application \
                     per packaged binary."
                );
            }
        }
    }
    Ok(())
}

pub(crate) fn require_deb_apk_maintainer(
    config: &anodizer_core::config::Config,
    nfpm_cfg: &anodizer_core::config::NfpmConfig,
    crate_name: &str,
    format: &str,
) -> Result<()> {
    if !format_requires_maintainer(format) {
        return Ok(());
    }
    if resolve_effective_maintainer(config, nfpm_cfg, crate_name).is_some() {
        return Ok(());
    }
    let id = nfpm_cfg.id.as_deref().unwrap_or("default");
    bail!(
        "nfpm config '{id}' builds a '{format}' package for crate '{crate_name}' but its \
         Maintainer field is empty and could not be derived. A '{format}' package with no \
         Maintainer ships incomplete metadata — the repository index marks it \"unknown\" \
         (and for deb, lintian rejects it). Set it via the `maintainer:` field on this nfpm \
         config (e.g. `maintainer: \"Jane Doe <jane@example.com>\"`) or add an `authors` \
         entry to the crate's Cargo.toml so anodizer can derive it."
    );
}

/// Evaluate one nfpm config's `if:` gate against the current template vars.
///
/// `Ok(true)` means the config proceeds; `Ok(false)` means a falsy `if:`
/// suppresses it, so the offline `nfpm_yaml_configs_for_crate` emits no YAML
/// for it. The build reads the same gate in the same scope through
/// `crate_entry_runs` in `should_skip_nfpm_config`, which also reports it.
pub(crate) fn nfpm_config_if_proceeds(
    ctx: &Context,
    nfpm_cfg: &anodizer_core::config::NfpmConfig,
    nfpm_id_for_log: &str,
) -> Result<bool> {
    anodizer_core::config::evaluate_if_condition(
        nfpm_cfg.if_condition.as_deref(),
        &format!("nfpm config '{nfpm_id_for_log}'"),
        |t| ctx.render_template(t),
    )
}

/// Collect the packaging-eligible artifacts for one crate: every Binary /
/// Header / CArchive / CShared artifact whose target triple nfpm can package
/// (`is_nfpm_target`). Both the build's `run` loop and the offline
/// `nfpm_yaml_configs_for_crate` renderer start from this exact set so the
/// validated (config × target × format) universe equals the built one.
pub(crate) fn nfpm_eligible_artifacts(ctx: &Context, crate_name: &str) -> Vec<Artifact> {
    let nfpm_artifact_kinds = &[
        ArtifactKind::Binary,
        ArtifactKind::Header,
        ArtifactKind::CArchive,
        ArtifactKind::CShared,
    ];
    ctx.artifacts
        .by_kinds_and_crate(nfpm_artifact_kinds, crate_name)
        .into_iter()
        .filter(|b| {
            b.target
                .as_deref()
                // Windows binaries are eligible solely for the msix format;
                // the per-format windows↔msix gate skips them everywhere else.
                .map(|t| {
                    anodizer_core::target::is_nfpm_target(t) || anodizer_core::target::is_windows(t)
                })
                .unwrap_or(false)
        })
        .cloned()
        .collect()
}
