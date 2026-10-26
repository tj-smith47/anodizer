//! `publish_top_level_homebrew_casks` — emits cask `.rb` files from the
//! top-level `homebrew_casks:` config block (independent of any per-crate
//! homebrew config).
use super::cask::{
    CaskParams, generate_cask_parts, render_additional_url_params, render_uninstall_block,
    render_zap_block,
};
use super::cask_scope::has_top_level_cask_artifact;
use super::commit_msg::render_commit_msg;
use super::formula::build_depends_directives;
use anodizer_core::config::HomebrewCaskConfig;
use anodizer_core::context::Context;
use anodizer_core::log::StageLogger;
use anyhow::{Context as _, Result};

/// The pull-request title for a cask bump, for both top-level
/// `homebrew_casks:` entries and a per-crate cask that opens its own PR.
/// Shared with the reconcile probe so a converged re-run looks for the title
/// this function produced.
pub(crate) fn cask_pr_title(cask_name: &str, version: &str) -> String {
    format!("Update {} cask to {}", cask_name, version)
}

/// Resolve the effective homepage for a top-level cask entry.
///
/// Per-cask `homepage` wins; when unset, fall back to the project-level
/// homepage via [`Config::meta_homepage_project`]: the top-level
/// `metadata.homepage` if set, else the primary crate's `Cargo.toml`-derived
/// homepage. A top-level cask is not bound to a single crate, so this resolves
/// project-level metadata. The per-crate cask renderer in `homebrew::cask`
/// keys on the owning crate via `meta_homepage_for(crate_name)`.
///
/// [`Config::meta_homepage_project`]: anodizer_core::config::Config::meta_homepage_project
fn resolve_top_cask_homepage<'a>(
    cask_cfg: &'a HomebrewCaskConfig,
    ctx: &'a Context,
) -> Option<&'a str> {
    cask_cfg
        .homepage
        .as_deref()
        .or_else(|| ctx.config.meta_homepage_project())
}

/// Resolve the effective description for a top-level cask entry.
///
/// Per-cask `description` wins; when unset, fall back to the
/// project-level `metadata.description`. Symmetric with
/// [`resolve_top_cask_homepage`].
fn resolve_top_cask_description<'a>(
    cask_cfg: &'a HomebrewCaskConfig,
    ctx: &'a Context,
) -> Option<&'a str> {
    cask_cfg
        .description
        .as_deref()
        .or_else(|| ctx.config.meta_description_project())
}

/// Remove a stale `Formula/<name>.rb` from a cloned tap working tree so the
/// freshly-written `Casks/<name>.rb` is authoritative for `brew install
/// <name>`.
///
/// In a Homebrew tap a same-named **Formula shadows a Cask**: with both
/// `Formula/anodizer.rb` and `Casks/anodizer.rb` present, `brew install
/// anodizer` resolves the formula, pinning users to whatever (possibly
/// stale) version that formula declares. A project that has migrated to a
/// cask-only config therefore must also retire the old formula, or every
/// install silently serves the old binary.
///
/// Returns the removed path (so the caller can stage the deletion via
/// `git add`) or `None` when no stale formula exists. Only the bare
/// `Formula/<name>.rb` is touched — projects that legitimately publish
/// per-crate formulae are unaffected because the formula publisher drives
/// their formula path.
fn stage_stale_formula_removal(
    repo_path: &std::path::Path,
    cask_name: &str,
    log: &StageLogger,
) -> Result<Option<std::path::PathBuf>> {
    let stale_formula = repo_path.join("Formula").join(format!("{}.rb", cask_name));
    if !stale_formula.is_file() {
        return Ok(None);
    }
    std::fs::remove_file(&stale_formula).with_context(|| {
        format!(
            "homebrew_casks: remove stale formula {}",
            anodizer_core::path_util::display_path(&stale_formula)
        )
    })?;
    log.status(&format!(
        "removed stale Homebrew formula {} shadowing the cask",
        anodizer_core::path_util::display_path(&stale_formula)
    ));
    Ok(Some(stale_formula))
}

/// Outcome shape returned by [`publish_top_level_homebrew_casks`].
///
/// `pushed_any` mirrors the prior `bool` return — it gates whether the
/// caller records rollback targets for the tap.
///
/// `total` and `applicable` let the caller distinguish "no top-level
/// casks configured" (`total == 0`) from "casks configured but none in
/// scope" (`total > 0 && applicable == 0`). The latter is a per-crate
/// publish-only iteration over a library workspace where the cask's
/// declared `binaries:` are not present — a `NotApplicable` skip, not
/// a publish failure.
#[derive(Debug, Default)]
pub struct TopLevelCaskRunResult {
    pub pushed_any: bool,
    pub total: usize,
    pub applicable: usize,
}

/// A rendered top-level cask: the primary `.rb` body plus any versioned
/// alt-name files (one extra `.rb` per `myapp@<version>` entry).
pub(crate) struct RenderedTopCask {
    /// The rendered primary cask Ruby body.
    pub(crate) content: String,
    /// `(filename-stem, body)` for each versioned alt-name file.
    pub(crate) versioned_files: Vec<(String, String)>,
}

/// Render the Ruby cask a live publish would write for the `homebrew_casks:`
/// entry at `index`, honoring `skip_upload` and the `if:` condition (evaluated without
/// printing; the publish loop reports the skip), and the macOS-artifact
/// applicability check (no darwin artifact in scope ⇒ not applicable).
///
/// Returns `Ok(None)` when the entry is skipped (`skip_upload` / falsy `if`) or
/// not applicable (no matching macOS artifact). Errors only on a genuine
/// misconfiguration (an `ids:` filter that matches no darwin artifact when other
/// darwin artifacts exist, or a missing url/sha256). It does NOT consult
/// `ctx.is_dry_run()` — the validator must render in dry-run; the live push loop
/// applies its own dry-run short-circuit before reaching the file write. The
/// live push path and the offline schema validator share this one render.
pub(crate) fn render_top_level_cask_entry(
    ctx: &Context,
    index: usize,
    cask_cfg: &HomebrewCaskConfig,
    log: &StageLogger,
) -> Result<Option<RenderedTopCask>> {
    let display_name = top_cask_display_name(ctx, cask_cfg, log)?;
    let cask_name = super::cask::cask_name_for(&display_name);

    if top_cask_skip_gates_trip(ctx, index, cask_cfg, &cask_name, log, false)? {
        return Ok(None);
    }
    render_top_level_cask_inner(ctx, cask_cfg, &display_name, log)
}

/// The rendered `name:` of a `homebrew_casks:` entry, the project name when
/// unset. The cask token is [`super::cask::cask_name_for`] of it.
fn top_cask_display_name(
    ctx: &Context,
    cask_cfg: &HomebrewCaskConfig,
    log: &StageLogger,
) -> Result<String> {
    super::cask_template::rendered_cask_name(
        ctx,
        log,
        "homebrew_casks.name",
        cask_cfg.name.as_deref().unwrap_or(&ctx.config.project_name),
    )
}

/// True when a `homebrew_casks:` entry's `skip_upload:` or `if:` gate
/// trips. The skip line prints on `log` only when `report_skip` is set,
/// which the publish loop does and the render-only paths do not, so it
/// prints once per command. The gate is read by the shared entry reader,
/// per crate the entry selects, the same reader the plan line asks. A
/// `skip_upload` warning prints through the logger
/// [`Context::claim_render_log`] hands the entry, so it prints once per
/// command in every mode.
fn top_cask_skip_gates_trip(
    ctx: &Context,
    index: usize,
    cask_cfg: &HomebrewCaskConfig,
    cask_name: &str,
    log: &StageLogger,
    report_skip: bool,
) -> Result<bool> {
    let warn_log = ctx.claim_render_log(
        &format!(
            "{} skip_upload",
            super::cask_scope::top_level_cask_render_key(index)
        ),
        log,
    );
    let gate = anodizer_core::entry_gate::top_level_entry_gate(
        ctx,
        cask_cfg.ids.as_deref(),
        None,
        cask_cfg.skip_upload.as_ref(),
        cask_cfg.if_condition.as_deref(),
        Some(&warn_log),
    )
    .with_context(|| {
        format!("homebrew_casks entry '{cask_name}': read the skip_upload and if gates")
    })?;
    if gate.is_active() {
        return Ok(false);
    }
    if report_skip {
        for line in gate.skip_lines(ctx, &format!("cask '{cask_name}'"), cask_cfg.ids.as_deref()) {
            log.status(&line);
        }
    }
    Ok(true)
}

/// Skip-unaware top-level cask render: assumes `skip_upload` and `if:` have
/// already been evaluated. Resolves the macOS artifact, builds the cask params,
/// and renders the Ruby body (plus versioned alt-name bodies).
///
/// Returns `Ok(None)` when no in-scope macOS artifact matches — a
/// config-vs-scope mismatch the caller treats as not-applicable (a sharded /
/// Linux-only snapshot hits this). Errors only on a genuine misconfiguration
/// (`ids:` matching no darwin artifact when other darwin artifacts exist, or a
/// missing url/sha256). The live publish loop and
/// [`render_top_level_cask_entry`] share this body so each `if`/skip gate is
/// evaluated exactly once per path.
fn render_top_level_cask_inner(
    ctx: &Context,
    cask_cfg: &HomebrewCaskConfig,
    display_name: &str,
    log: &StageLogger,
) -> Result<Option<RenderedTopCask>> {
    let version = ctx.version();
    // The token is normalised; the `name "..."` stanza is the human-readable
    // name, so it carries the spelling the user wrote.
    let cask_name = &super::cask::cask_name_for(display_name);

    if !has_top_level_cask_artifact(ctx, cask_cfg.ids.as_deref()) {
        // Distinguish "no darwin build exists at all" (a genuine
        // NotApplicable skip — e.g. a Linux-only pipeline or a per-crate
        // publish-only pass over a library workspace) from "an `ids:` filter
        // is set but matched no darwin artifact" (a typo'd id, or an id that
        // produces no macOS build). The latter is a misconfiguration: the
        // cask would silently never publish. Report it as an error so the
        // typo is caught at release time, before `brew install` 404s.
        let ids_set = cask_cfg.ids.as_deref().is_some_and(|ids| !ids.is_empty());
        if ids_set && has_top_level_cask_artifact(ctx, None) {
            anyhow::bail!(
                "homebrew_casks: cask '{}' has `ids: {}` but no macOS artifact \
                 matches those ids, even though other macOS artifacts exist. This is \
                 almost always a typo in `ids:` — check the id names against your \
                 build matrix. Remove the `ids:` filter to accept any macOS artifact.",
                cask_name,
                anodizer_core::text::bracketed(cask_cfg.ids.as_deref().unwrap_or(&[]))
            );
        }
        log.skip_line(
            ctx.options.show_skipped,
            &format!(
                "skipped cask '{}' — no macOS artifact in scope (not applicable)",
                cask_name
            ),
        );
        return Ok(None);
    }

    // Build per-platform `on_macos` / `on_linux` blocks across the whole
    // release (scoped by the same `ids:` filter as the single-artifact
    // lookup above), each carrying one `on_arm` / `on_intel` entry per
    // architecture. A release that builds both `darwin/amd64` and
    // `darwin/arm64` must emit a per-arch body so each Mac downloads the
    // binary built for its architecture; a single flat `url` would ship one
    // architecture's binary to every Mac.
    let vars = super::cask_template::cask_template_vars(ctx);
    // The homepage and description fall back to the project metadata before
    // the config is rendered, so the chosen value is rendered once.
    let resolved = HomebrewCaskConfig {
        homepage: resolve_top_cask_homepage(cask_cfg, ctx).map(str::to_string),
        description: resolve_top_cask_description(cask_cfg, ctx).map(str::to_string),
        ..cask_cfg.clone()
    };
    let rendered = super::cask_template::render_cask_config(ctx, &vars, log, &resolved)?;
    let url_template = cask_cfg.url.as_ref().and_then(|u| u.template.as_deref());
    let platform_blocks = super::cask_scope::build_cask_platform_blocks(
        ctx,
        &vars,
        &super::cask_scope::CaskArtifactScope::TopLevel {
            ids: cask_cfg.ids.as_deref(),
        },
        &version,
        url_template,
        &format!("cask '{}'", cask_name),
        log,
    )?;

    // Use the per-arch blocks only when more than one OS×arch slot is present;
    // a single slot keeps the flat single-`url` body so single-arch projects
    // don't get pointless `on_arm` / `on_intel` wrappers.
    let use_platforms = super::cask_scope::download_count(&platform_blocks) > 1;
    let (url, sha256) = if use_platforms {
        (String::new(), String::new())
    } else {
        let only = super::cask_scope::single_macos_download(&platform_blocks).ok_or_else(|| {
            anyhow::anyhow!(
                "homebrew_casks: artifact for cask '{}' has no 'url' metadata \
                 and no url.template configured to synthesize one. A cask with \
                 an empty `url \"\"` line is rejected by `brew style` and fails \
                 on `brew install` (no download endpoint). Either set \
                 `homebrew_casks[].url.template` to render a URL from \
                 `{{{{ .Tag }}}}` / `{{{{ .Os }}}}` / `{{{{ .Arch }}}}`, or \
                 ensure the release stage seeds `metadata.url` onto the \
                 macOS artifact for '{}'.",
                cask_name,
                cask_name
            )
        })?;
        (only.url.clone(), only.sha256.clone())
    };

    // Pre-render multi-key uninstall + zap blocks (see
    // `cask::render_zap_block` doc-comment).
    let uninstall_block = render_uninstall_block(rendered.uninstall.as_ref());
    let zap_block = render_zap_block(rendered.zap.as_ref());

    // Pre-render Ruby kwargs continuation for the `url` line.
    let url_extras_top = rendered
        .url
        .as_ref()
        .map(|u| render_additional_url_params(u, super::cask::URL_ARGS_INDENT))
        .unwrap_or_default();
    let url_extras_arch = rendered
        .url
        .as_ref()
        .map(|u| render_additional_url_params(u, super::cask::ARCH_URL_ARGS_INDENT))
        .unwrap_or_default();

    let empty_vec: Vec<String> = Vec::new();
    // Map config-side `HomebrewCaskBinary` (untagged enum: bare string OR
    // `{ name, target }`) into the template-side `CaskBinaryEntry` shape
    // — same translation used in the per-crate cask renderer.
    //
    // Default to a single `binary "<cask_name>"` ONLY when neither `binaries:`
    // nor `app:` is configured, so a cask declares at least one artifact stanza
    // without emitting a spurious `binary` alongside an explicit `app`. Mirrors
    // the per-crate cask renderer's default (`cask_scope::generate_cask_from_context`).
    let configured_binaries: Vec<super::cask::CaskBinaryEntry> = rendered
        .binaries
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|b| super::cask::CaskBinaryEntry {
            name: b.name().to_string(),
            target: b.target().map(str::to_string),
        })
        .collect();
    let default_binaries;
    let binaries: &[super::cask::CaskBinaryEntry] =
        if configured_binaries.is_empty() && rendered.app.is_none() {
            default_binaries = vec![super::cask::CaskBinaryEntry {
                name: cask_name.to_string(),
                target: None,
            }];
            &default_binaries
        } else {
            &configured_binaries
        };

    // Build depends_on directives from structured config
    let depends_directives = build_depends_directives(rendered.dependencies.as_deref());
    let conflicts_directives = super::cask::conflicting_casks(rendered.conflicts.as_deref());

    let [
        preflight,
        postflight,
        uninstall_preflight,
        uninstall_postflight,
    ] = super::cask_template::cask_hooks(rendered.hooks.as_ref());

    // Extract completions
    let completions_bash = rendered
        .completions
        .as_ref()
        .and_then(|c| c.bash.as_deref());
    let completions_zsh = rendered.completions.as_ref().and_then(|c| c.zsh.as_deref());
    let completions_fish = rendered
        .completions
        .as_ref()
        .and_then(|c| c.fish.as_deref());

    let manpages = rendered.manpages.as_deref().unwrap_or(&empty_vec);

    // Pre-render `alternative_names` entries through the template engine
    // (`myproject@{{ .Version }}` style) and split into aliases vs
    // versioned-file emission. Aliases stay inside the primary file;
    // versioned alt-names get their own `.rb`.
    let rendered_alts = super::cask::render_alternative_names(
        ctx.template_vars(),
        cask_cfg.alternative_names.as_deref().unwrap_or(&empty_vec),
    )?;
    let (alias_alts, versioned_alts) =
        super::cask::split_alternative_names(&rendered_alts, cask_name);

    let params = CaskParams {
        name: cask_name,
        display_name,
        alternative_names: &alias_alts,
        version: &version,
        sha256: &sha256,
        url: &url,
        url_extras: &url_extras_top,
        url_extras_indented: &url_extras_arch,
        homepage: rendered.homepage.as_deref(),
        description: rendered.description.as_deref(),
        app: rendered.app.as_deref(),
        binaries,
        caveats: rendered.caveats.as_deref(),
        zap_block: &zap_block,
        uninstall_block: &uninstall_block,
        custom_block: rendered.custom_block.as_deref(),
        service: rendered.service.as_deref(),
        livecheck: super::livecheck::render_cask_livecheck(rendered.livecheck.as_ref(), log)?,
        manpages,
        completions_bash,
        completions_zsh,
        completions_fish,
        depends_on: &depends_directives,
        conflicts_with: &conflicts_directives,
        depends_on_macos: rendered.depends_on_macos,
        preflight,
        postflight,
        uninstall_preflight,
        uninstall_postflight,
        platforms: if use_platforms {
            platform_blocks
        } else {
            Vec::new()
        },
        generate_completions: rendered
            .generate_completions_from_executable
            .as_ref()
            .and_then(super::cask::render_generate_completions),
    };

    super::cask_custom_block::warn_unread_custom_block(&params, log);
    // Final-text chokepoint: a residual `{{ … }}` means a config field escaped
    // rendering — fail strict, warn lenient — before the cask is written or
    // pushed. Ruby `#{}` interpolation is not scanned, so `#{version}` is safe.
    let content = super::cask_template::finish_cask_text(ctx, log, generate_cask_parts(&params)?)?;

    // Emit one extra `.rb` per versioned alt-name (e.g. `myapp@1.2.3.rb`)
    // so users can `brew install myapp@1.2.3` to pin / downgrade.
    let mut versioned_files: Vec<(String, String)> = Vec::with_capacity(versioned_alts.len());
    for alt in &versioned_alts {
        let alt_params = CaskParams {
            name: alt,
            display_name: alt,
            alternative_names: &[],
            ..super::cask_scope::clone_cask_params(&params)
        };
        let alt_body =
            super::cask_template::finish_cask_text(ctx, log, generate_cask_parts(&alt_params)?)?;
        versioned_files.push((alt.clone(), alt_body));
    }

    Ok(Some(RenderedTopCask {
        content,
        versioned_files,
    }))
}

/// Render every applicable top-level `homebrew_casks:` entry to its Ruby body
/// (and any versioned alt-name bodies), with no disk/network side effects.
///
/// Skipped / not-applicable / dry-run entries are omitted. An empty config
/// block yields an empty Vec. This is the render-only path the offline schema
/// validator drives, one [`render_top_level_cask_entry`] per entry.
pub(crate) fn render_top_level_homebrew_casks(
    ctx: &Context,
    log: &StageLogger,
) -> Result<Vec<String>> {
    let entries = match ctx.config.homebrew_casks {
        Some(ref v) if !v.is_empty() => v.clone(),
        _ => return Ok(Vec::new()),
    };
    let mut out: Vec<String> = Vec::new();
    for (index, cask_cfg) in entries.iter().enumerate() {
        let owner = super::cask_scope::top_level_cask_owner(ctx, cask_cfg.ids.as_deref());
        if !anodizer_core::crate_scope::publishes_owned_entry(ctx, &owner)
            || anodizer_core::crate_scope::owned_entry_left_out(ctx, &owner, "homebrew").is_some()
        {
            continue;
        }
        let render_log =
            ctx.claim_render_log(&super::cask_scope::top_level_cask_render_key(index), log);
        let Some(rendered) = render_top_level_cask_entry(ctx, index, cask_cfg, &render_log)? else {
            continue;
        };
        out.push(rendered.content);
        for (_alt, body) in rendered.versioned_files {
            out.push(body);
        }
    }
    Ok(out)
}

/// Render and push every entry in `homebrew_casks:`. See
/// `TopLevelCaskRunResult` for the returned counts. Each push is recorded
/// as it goes through (`record_tap_push`), so a failure on a later cask
/// still leaves the taps written before it on the row.
pub fn publish_top_level_homebrew_casks(
    ctx: &mut Context,
    log: &StageLogger,
) -> Result<TopLevelCaskRunResult> {
    // Clone the entries so the loop body can call `&mut Context`
    // helpers (e.g. `ctx.record_publisher_outcome`) without holding
    // an immutable borrow on `ctx.config.homebrew_casks` across the
    // mutation. The top-level cask list is bounded (a handful of
    // entries per release) so the clone cost is negligible.
    let entries = match ctx.config.homebrew_casks {
        Some(ref v) if !v.is_empty() => v.clone(),
        _ => return Ok(TopLevelCaskRunResult::default()),
    };
    let total = entries.len();
    let mut pushed_any = false;
    let mut applicable = 0usize;

    for (index, cask_cfg) in entries.iter().enumerate() {
        let display_name = top_cask_display_name(ctx, cask_cfg, log)?;
        let cask_name = super::cask::cask_name_for(&display_name);
        let version = ctx.version();

        let owner = super::cask_scope::top_level_cask_owner(ctx, cask_cfg.ids.as_deref());
        if !anodizer_core::crate_scope::publishes_owned_entry(ctx, &owner) {
            anodizer_core::crate_scope::report_owned_elsewhere(
                ctx,
                log,
                &format!("cask '{cask_name}'"),
                std::slice::from_ref(&owner),
            );
            continue;
        }
        if let Some(reason) =
            anodizer_core::crate_scope::owned_entry_left_out(ctx, &owner, "homebrew")
        {
            anodizer_core::crate_scope::report_left_out(ctx, log, reason);
            continue;
        }

        if top_cask_skip_gates_trip(ctx, index, cask_cfg, &cask_name, log, true)? {
            continue;
        }

        // Repository is required for top-level cask.
        let repo_cfg = cask_cfg.repository.as_ref();
        let Some((repo_owner, repo_name)) = crate::publisher_helpers::absorb_entry_skip(
            ctx,
            log,
            "homebrew-cask",
            &cask_name,
            crate::util::resolve_repo_owner_name(repo_cfg).ok_or_else(|| {
                anodizer_core::pipe_skip::entry_skip(
                    crate::publisher_helpers::MISSING_REPOSITORY_REASON,
                )
            }),
        )?
        else {
            continue;
        };
        let Some(pr_token) = crate::publisher_helpers::absorb_entry_skip(
            ctx,
            log,
            "homebrew-cask",
            &cask_name,
            crate::publisher_helpers::pr_token_before_push(ctx, repo_cfg, "HOMEBREW_TAP_TOKEN"),
        )?
        else {
            continue;
        };

        // Directory defaults to "Casks". A warning is emitted
        // when the resolved value is not "Casks" since a non-default cask
        // directory typically breaks `brew install` on end-user machines
        // (homebrew-cask only auto-discovers files under "Casks/").
        let directory = super::resolve_cask_directory(cask_cfg.directory.as_deref(), ctx)?;
        if directory != "Casks" {
            log.warn(&format!(
                "cask directory {:?} might not work properly for end users; \
                 the homebrew-cask convention is \"Casks\"",
                directory
            ));
        }

        if ctx.is_dry_run() {
            ctx.note_dry_run_publish("homebrew");
            log.status(&format!(
                "(dry-run) would update Homebrew cask '{}/{}' in {}/{}/{}",
                repo_owner, repo_name, repo_owner, repo_name, directory
            ));
            continue;
        }

        // Render the cask Ruby via the skip-unaware inner (skip / `if` already
        // ran above; the `directory` warning + dry-run gate ran too). A `None`
        // return is a config-vs-scope mismatch — no in-scope macOS artifact —
        // which reads as not applicable. Same render the offline schema
        // validator drives.
        let render_log =
            ctx.claim_render_log(&super::cask_scope::top_level_cask_render_key(index), log);
        let Some(rendered) =
            render_top_level_cask_inner(ctx, cask_cfg, &display_name, &render_log)?
        else {
            continue;
        };
        applicable += 1;
        let content = rendered.content;
        let versioned_files = rendered.versioned_files;

        // Clone tap repo, write cask, commit, push.
        let tmp_dir = tempfile::tempdir().context("homebrew_casks: create temp dir")?;
        let repo_path = tmp_dir.path();

        let token = crate::util::resolve_repo_token(ctx, repo_cfg, Some("HOMEBREW_TAP_TOKEN"))?;
        crate::util::clone_repo(
            ctx,
            repo_cfg,
            &repo_owner,
            &repo_name,
            token.as_deref(),
            repo_path,
            "homebrew_casks",
            log,
        )?;

        let cask_dir = repo_path.join(&directory);
        std::fs::create_dir_all(&cask_dir)
            .with_context(|| format!("homebrew_casks: create {} dir", directory))?;

        let cask_path = cask_dir.join(format!("{}.rb", cask_name));
        std::fs::write(&cask_path, &content).with_context(|| {
            format!(
                "homebrew_casks: write cask file {}",
                anodizer_core::path_util::display_path(&cask_path)
            )
        })?;
        log.status(&format!(
            "wrote Homebrew cask {}",
            anodizer_core::path_util::display_path(&cask_path)
        ));

        // Emit one extra `.rb` per versioned alt-name (e.g. `myapp@1.2.3.rb`)
        // so users can `brew install myapp@1.2.3` to pin / downgrade.
        let mut written_paths: Vec<std::path::PathBuf> = vec![cask_path.clone()];
        for (alt, alt_body) in &versioned_files {
            let alt_path = cask_dir.join(format!("{}.rb", alt));
            std::fs::write(&alt_path, alt_body).with_context(|| {
                format!(
                    "homebrew_casks: write versioned cask file {}",
                    anodizer_core::path_util::display_path(&alt_path)
                )
            })?;
            log.status(&format!(
                "wrote Homebrew cask {}",
                anodizer_core::path_util::display_path(&alt_path)
            ));
            written_paths.push(alt_path);
        }

        // Remove any stale `Formula/<name>.rb` shadowing this cask, staging
        // the deletion alongside the cask write so the cask is authoritative
        // in the same commit.
        if let Some(removed) = stage_stale_formula_removal(repo_path, &cask_name, log)? {
            written_paths.push(removed);
        }

        // Render commit message.
        let commit_msg = render_commit_msg(
            cask_cfg.commit_msg_template.as_deref(),
            &cask_name,
            &version,
            "cask",
            log,
            ctx.render_is_strict(),
        )?;

        let path_strings: Vec<String> = written_paths
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        let path_refs: Vec<&str> = path_strings.iter().map(String::as_str).collect();
        let commit_opts =
            crate::util::resolve_commit_opts(ctx, cask_cfg.commit_author.as_ref(), log)?;
        let branch = crate::util::resolve_branch_or_versioned(ctx, repo_cfg, &cask_name, &version);
        // Rendered before the push: a template error here must not come
        // after a commit already reached the tap.
        let update_existing_pr = match cask_cfg.update_existing_pr.as_ref() {
            Some(v) => v
                .try_evaluates_to_true(|tmpl| ctx.render_template(tmpl))
                .context("homebrew cask: render update_existing_pr condition")?,
            None => false,
        };
        let outcome = crate::util::commit_and_push_with_opts(
            repo_path,
            &path_refs,
            &commit_msg,
            branch.as_deref(),
            "homebrew_casks",
            &commit_opts,
            log,
        )?;
        match &outcome {
            crate::util::CommitOutcome::Pushed { commit } => {
                pushed_any = true;
                super::publisher::record_tap_push(
                    ctx,
                    super::publisher::cask_evidence_label(cask_cfg),
                    &repo_owner,
                    &repo_name,
                    branch.as_deref(),
                    commit,
                );
                log.status(&format!(
                    "Homebrew tap {}/{} updated with cask '{}' in {}",
                    repo_owner, repo_name, cask_name, directory
                ));
            }
            crate::util::CommitOutcome::NoChanges => {
                log.status(&format!(
                    "nothing to push, cask '{}' already up to date",
                    cask_name
                ));
            }
        }

        // Submit a PR if pull_request.enabled is set.
        let pr_branch = branch.as_deref().unwrap_or("main");
        let pr_outcome = crate::util::maybe_submit_pr(
            repo_path,
            repo_cfg,
            &crate::util::PrOrigin {
                repo_owner: &repo_owner,
                repo_name: &repo_name,
                branch_name: pr_branch,
                update_existing_pr,
                github_urls: ctx.config.github_urls.as_ref(),
            },
            &cask_pr_title(&cask_name, &version),
            &format!(
                "## Cask\n- **Name**: {}\n- **Version**: {}\n\n{}",
                cask_name,
                version,
                crate::util::SUBMITTED_BY_FOOTER
            ),
            "homebrew_casks",
            log,
            pr_token.as_deref(),
            &|s| ctx.render_template(s),
        )?;

        // Sticky-pending: once any cask in this top-level group
        // records a Pending outcome (e.g. PR-already-exists skip), a
        // subsequent successful cask must NOT clear it. The dispatch
        // row reports the most cautious status across the entire
        // group — "succeeded" would be a lie if even one cask
        // skipped. Implementation: only call `record_publisher_outcome`
        // on the `Some(outcome)` arm; the `None` (success) arm leaves
        // the slot untouched. Iteration order across casks is
        // therefore irrelevant.
        super::publisher::record_tap_pr_url(ctx, outcome.commit(), pr_outcome.url);
        if let Some(outcome) = pr_outcome.outcome {
            ctx.record_publisher_outcome(outcome);
        }
    }

    Ok(TopLevelCaskRunResult {
        pushed_any,
        total,
        applicable,
    })
}

#[cfg(test)]
#[allow(clippy::field_reassign_with_default)]
mod tests {
    use super::{
        resolve_top_cask_description, resolve_top_cask_homepage, stage_stale_formula_removal,
    };
    use anodizer_core::PublisherOutcome;
    use anodizer_core::config::{Config, HomebrewCaskConfig, MetadataConfig};
    use anodizer_core::context::{Context, ContextOptions};
    use anodizer_core::log::{StageLogger, Verbosity};

    /// A cask publish into a tap that still carries `Formula/<name>.rb` must
    /// retire that stale formula (so the cask is authoritative for `brew
    /// install <name>`), returning the removed path for staging. The cask
    /// file itself is unaffected — only the shadowing formula is removed.
    #[test]
    fn stale_formula_is_removed_on_cask_publish() {
        let log = StageLogger::new("publish", Verbosity::Quiet);
        let tap = tempfile::tempdir().expect("temp tap");
        let repo = tap.path();

        // Simulate a tap working tree mid-migration: an old formula AND a
        // freshly-written cask for the same token.
        std::fs::create_dir_all(repo.join("Formula")).unwrap();
        std::fs::create_dir_all(repo.join("Casks")).unwrap();
        let formula = repo.join("Formula").join("anodizer.rb");
        let cask = repo.join("Casks").join("anodizer.rb");
        std::fs::write(
            &formula,
            "class Anodizer < Formula\n  version \"0.5.0\"\nend\n",
        )
        .unwrap();
        std::fs::write(&cask, "cask \"anodizer\" do\n  version \"0.9.1\"\nend\n").unwrap();

        let removed = stage_stale_formula_removal(repo, "anodizer", &log)
            .expect("removal must not error")
            .expect("a stale formula was present, so its path must be returned");

        assert_eq!(removed, formula, "returned path must be the stale formula");
        assert!(
            !formula.exists(),
            "stale Formula/anodizer.rb must be removed so the cask wins"
        );
        assert!(
            cask.exists(),
            "the cask file must remain present after formula cleanup"
        );
    }

    /// When no stale formula exists, the cleanup is a no-op: returns `None`
    /// and touches nothing. Guards against spuriously staging a phantom
    /// deletion in the common cask-from-scratch case.
    #[test]
    fn no_stale_formula_is_a_noop() {
        let log = StageLogger::new("publish", Verbosity::Quiet);
        let tap = tempfile::tempdir().expect("temp tap");
        let repo = tap.path();
        std::fs::create_dir_all(repo.join("Casks")).unwrap();
        std::fs::write(repo.join("Casks").join("anodizer.rb"), "cask\n").unwrap();

        let removed =
            stage_stale_formula_removal(repo, "anodizer", &log).expect("noop must not error");
        assert!(
            removed.is_none(),
            "no formula present => nothing removed, nothing staged"
        );
    }

    /// When per-cask `homepage` is unset, the resolver returns the
    /// project-level `metadata.homepage`. Same fallback shape used by
    /// the rendered Cask file, so the rendered Ruby will carry the
    /// metadata-level value.
    #[test]
    fn cask_uses_meta_homepage_when_unset() {
        let mut config = Config::default();
        config.metadata = Some(MetadataConfig {
            homepage: Some("https://metadata.example.com".to_string()),
            description: Some("metadata description".to_string()),
            ..Default::default()
        });
        let ctx = Context::new(config, ContextOptions::default());

        let cask_cfg = HomebrewCaskConfig {
            homepage: None,
            description: None,
            ..Default::default()
        };
        assert_eq!(
            resolve_top_cask_homepage(&cask_cfg, &ctx),
            Some("https://metadata.example.com"),
            "missing per-cask homepage must inherit metadata.homepage"
        );
        assert_eq!(
            resolve_top_cask_description(&cask_cfg, &ctx),
            Some("metadata description"),
            "missing per-cask description must inherit metadata.description"
        );
    }

    /// Per-cask `homepage` set explicitly wins over the project-level
    /// metadata.homepage fallback.
    #[test]
    fn cask_homepage_wins_over_meta_homepage() {
        let mut config = Config::default();
        config.metadata = Some(MetadataConfig {
            homepage: Some("https://metadata.example.com".to_string()),
            ..Default::default()
        });
        let ctx = Context::new(config, ContextOptions::default());

        let cask_cfg = HomebrewCaskConfig {
            homepage: Some("https://per-cask.example.com".to_string()),
            ..Default::default()
        };
        assert_eq!(
            resolve_top_cask_homepage(&cask_cfg, &ctx),
            Some("https://per-cask.example.com")
        );
    }

    /// When neither per-cask nor metadata.homepage is set, the resolver
    /// returns None so the renderer can omit the `homepage` line.
    #[test]
    fn cask_homepage_returns_none_when_neither_set() {
        let ctx = Context::new(Config::default(), ContextOptions::default());
        let cask_cfg = HomebrewCaskConfig::default();
        assert_eq!(resolve_top_cask_homepage(&cask_cfg, &ctx), None);
        assert_eq!(resolve_top_cask_description(&cask_cfg, &ctx), None);
    }

    /// Sticky-pending semantic: a cask that records `PendingValidation`
    /// followed by a cask that records nothing must leave the slot at
    /// `PendingValidation`. Models "cask A's PR already exists; cask B
    /// pushed cleanly" — the group row must still read pending.
    #[test]
    fn sticky_pending_preserves_pending_when_next_cask_succeeds() {
        let mut ctx = Context::test_fixture();
        // Cask A: PR already exists → records PendingValidation.
        if let Some(outcome) = Some(PublisherOutcome::PendingValidation) {
            ctx.record_publisher_outcome(outcome);
        }
        // Cask B: succeeded → returns None; loop does not call
        // `record_publisher_outcome`, so the slot stays at Pending.
        let pr_outcome_b: Option<PublisherOutcome> = None;
        if let Some(outcome) = pr_outcome_b {
            ctx.record_publisher_outcome(outcome);
        }
        assert!(matches!(
            ctx.take_pending_outcome(),
            Some(PublisherOutcome::PendingValidation)
        ));
    }

    /// Converse: a cask that records nothing followed by a cask that
    /// records `PendingValidation` must leave the slot at
    /// `PendingValidation`. Order across casks is irrelevant —
    /// any single pending cask wins.
    #[test]
    fn sticky_pending_records_pending_when_later_cask_skips() {
        let mut ctx = Context::test_fixture();
        let pr_outcome_a: Option<PublisherOutcome> = None;
        if let Some(outcome) = pr_outcome_a {
            ctx.record_publisher_outcome(outcome);
        }
        if let Some(outcome) = Some(PublisherOutcome::PendingValidation) {
            ctx.record_publisher_outcome(outcome);
        }
        assert!(matches!(
            ctx.take_pending_outcome(),
            Some(PublisherOutcome::PendingValidation)
        ));
    }

    /// Baseline: when every cask succeeds (no Pending arm fires) the
    /// slot remains empty and dispatch defaults to Succeeded. Guards
    /// against accidentally clearing-then-recording None.
    #[test]
    fn sticky_pending_leaves_slot_empty_when_all_casks_succeed() {
        let mut ctx = Context::test_fixture();
        let outcomes: [Option<PublisherOutcome>; 2] = [None, None];
        for outcome in outcomes.into_iter().flatten() {
            ctx.record_publisher_outcome(outcome);
        }
        assert!(ctx.take_pending_outcome().is_none());
    }
}
