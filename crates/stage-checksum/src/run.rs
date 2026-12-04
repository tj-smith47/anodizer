//! `ChecksumStage`.
//!
//! The stage hashes every checksummable artifact for each crate, writes
//! either per-artifact sidecars (split mode) or a combined `checksums.txt`
//! per crate, and propagates `<algo> -> hex` back into source-artifact
//! metadata so downstream publishers (homebrew, scoop, krew, ...) can
//! reach it without re-hashing. The combined file itself is written in
//! `combined.rs`.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};

use anodizer_core::artifact::{Artifact, ArtifactKind, matches_id_filter};
use anodizer_core::config::{
    ChecksumConfig, ChecksumSplitFormat, CrateConfig, ExtraFileSpec, TemplatedExtraFile,
};
use anodizer_core::context::Context;
use anodizer_core::crate_scope::own_crate_scope_if_tagged;
use anodizer_core::log::StageLogger;
use anodizer_core::stage::Stage;

use super::combined::{
    SharedCombinedFile, propagate_checksum_metadata, sort_checksum_lines, write_combined_file,
};
use super::hashing::{format_checksum_line, hash_file, hash_hex_len, validate_algorithm};

/// Per-crate resolved checksum settings, merging global defaults with the
/// crate's own overrides.
pub(crate) struct ResolvedChecksumConfig {
    pub(crate) algorithm: String,
    pub(crate) name_template: Option<String>,
    pub(crate) extra_files: Option<Vec<ExtraFileSpec>>,
    pub(crate) templated_extra_files: Option<Vec<TemplatedExtraFile>>,
    pub(crate) ids_filter: Option<Vec<String>>,
    pub(crate) split: bool,
    pub(crate) split_format: ChecksumSplitFormat,
}

/// Global checksum defaults pulled from `defaults.checksum`.
struct GlobalChecksumDefaults {
    algorithm: String,
    name_template: Option<String>,
    extra_files: Option<Vec<ExtraFileSpec>>,
    templated_extra_files: Option<Vec<TemplatedExtraFile>>,
    ids: Option<Vec<String>>,
    split: Option<bool>,
    split_format: Option<ChecksumSplitFormat>,
}

// Extra-files glob resolution

/// Resolved extra file: the path on disk and an optional name_template override.
struct ResolvedExtraFile {
    path: PathBuf,
    name_template: Option<String>,
}

/// Resolve `extra_files` via the canonical `core::extrafiles::resolve` — thin
/// adapter that returns the local `ResolvedExtraFile` shape expected by the
/// rest of this module.
fn resolve_extra_files(
    specs: &[ExtraFileSpec],
    log: &anodizer_core::log::StageLogger,
) -> Result<Vec<ResolvedExtraFile>> {
    anodizer_core::extrafiles::resolve(specs, log)
        .map(|v| {
            v.into_iter()
                .map(|r| ResolvedExtraFile {
                    path: r.path,
                    name_template: r.name_template,
                })
                .collect()
        })
        .with_context(|| "checksum: resolve extra_files")
}

// ChecksumStage

/// Checksum stage: computes checksums for all build/archive artifacts.
///
/// **Note on `Artifacts` template variable**: This stage does NOT call
/// `ctx.refresh_artifacts_var()` because it only renders naming templates
/// (e.g. `name_template`, `extra_name_template`), with no user-facing release
/// body or announce templates where `{{ Artifacts }}` would be iterated.
/// The `Artifacts` variable is refreshed by the release and announce stages
/// just before they render their body templates.
pub struct ChecksumStage;

impl Stage for ChecksumStage {
    fn name(&self) -> &str {
        "checksum"
    }

    fn run(&self, ctx: &mut Context) -> Result<()> {
        let log = ctx.logger("checksum");
        let dry_run = ctx.is_dry_run();

        let selected = ctx.options.selected_crates.clone();
        let dist = ctx.config.dist.clone();

        let globals = match load_global_defaults(ctx, &log)? {
            Some(g) => g,
            None => return refuse_stale_checksums(ctx, &[]),
        };

        validate_all_algorithms(&globals.algorithm, &ctx.config.crate_universe())?;

        // Collect crate configs up-front to avoid borrow conflicts.
        let crates: Vec<_> = ctx
            .config
            .selected_crates(&selected)
            .into_iter()
            .cloned()
            .collect();

        let mut new_artifacts: Vec<Artifact> = Vec::new();
        // Track extra-file paths already checksummed so a workspace run with
        // `defaults.checksum.extra_files` doesn't add the same line N times
        // across N per-crate combined files.
        let mut seen_extra_paths: std::collections::HashSet<PathBuf> =
            std::collections::HashSet::new();
        let mut combined_files: BTreeMap<PathBuf, SharedCombinedFile> = BTreeMap::new();

        for crate_cfg in &crates {
            let crate_name = &crate_cfg.name;
            if skipped_by(ctx, crate_name)?.is_some() {
                anodizer_core::entry_gate::report_crate_skip(
                    ctx, &log, "checksum", "checksum", crate_name,
                );
                continue;
            }
            let mut scope = own_crate_scope_if_tagged(ctx, crate_name)?;
            let ctx: &mut Context = &mut scope;

            let resolved = resolve_per_crate_config(crate_cfg, &globals);

            let source_artifacts = collect_source_artifacts(
                ctx,
                &log,
                crate_cfg,
                &resolved,
                &dist,
                &mut seen_extra_paths,
            )?;

            if source_artifacts.is_empty() {
                log.verbose(&format!(
                    "skipped checksums for crate '{crate_name}' — no checksummable artifacts"
                ));
                continue;
            }

            validate_split_name_template(&resolved, source_artifacts.len(), crate_name)?;

            let (combined_lines, mut sidecar_artifacts, artifact_checksums) =
                hash_and_emit_sidecars(ctx, &log, &source_artifacts, &resolved, &dist, dry_run)?;
            new_artifacts.append(&mut sidecar_artifacts);

            if !resolved.split {
                let combined_artifact = write_combined_file(
                    ctx,
                    &resolved,
                    &dist,
                    crate_name,
                    combined_lines,
                    &source_artifacts,
                    &mut combined_files,
                )?;
                // A file several crates share is one artifact, owned by the
                // first crate, whose crate list names every crate in it.
                match new_artifacts
                    .iter_mut()
                    .find(|a| a.kind == ArtifactKind::Checksum && a.path == combined_artifact.path)
                {
                    Some(earlier) => earlier.metadata.extend(combined_artifact.metadata),
                    None => new_artifacts.push(combined_artifact),
                }
            } else {
                log.skip_line(
                    ctx.options.show_skipped,
                    &format!(
                        "skipped combined checksums file for crate '{crate_name}' — split mode"
                    ),
                );
            }

            propagate_checksum_metadata(ctx, &artifact_checksums);
        }

        // A file the crates share holds every crate's lines only once the
        // last of them is hashed, so each is written once, here.
        for (path, shared) in &combined_files {
            if !dry_run {
                std::fs::create_dir_all(&dist).with_context(|| {
                    format!(
                        "checksum: create dist dir {}",
                        anodizer_core::path_util::display_path(&dist)
                    )
                })?;
                std::fs::write(path, shared.content()).with_context(|| {
                    format!(
                        "checksum: write combined file {}",
                        anodizer_core::path_util::display_path(path)
                    )
                })?;
            }
            log.status(&format!(
                "{}combined checksums → {}",
                if dry_run { "(dry-run) " } else { "" },
                anodizer_core::path_util::display_path(path)
            ));
        }

        let written: Vec<PathBuf> = new_artifacts.iter().map(|a| a.path.clone()).collect();
        for artifact in new_artifacts {
            ctx.artifacts.add(artifact);
        }

        refuse_stale_checksums(ctx, &written)
    }
}

/// The config `skip` that turns the checksum stage off for `crate_name` in
/// this run: `defaults.checksum.skip`, read in the crate's scope when it is
/// a template and the crates tag separately, then the crate's own
/// `checksum.skip`. `None` when the stage hashes the crate's artifacts.
///
/// The stage's own run decides through this function, so a caller that asks
/// before the stage runs gets the stage's answer.
///
/// ```no_run
/// # fn main() -> anyhow::Result<()> {
/// # let mut ctx: anodizer_core::context::Context = unimplemented!();
/// if let Some(skip) = anodizer_stage_checksum::skipped_by(&mut ctx, "app")? {
///     println!("no checksum file for app: {skip}");
/// }
/// # Ok(()) }
/// ```
///
/// # Errors
///
/// A `skip` template does not render, or the crate's scope cannot be
/// entered.
pub fn skipped_by(ctx: &mut Context, crate_name: &str) -> Result<Option<String>> {
    let global = ctx
        .config
        .defaults
        .as_ref()
        .and_then(|d| d.checksum.as_ref())
        .and_then(|c| c.skip.clone());
    if let Some(skip) = global {
        let skipped =
            if skip.is_template() && anodizer_core::crate_scope::crates_tagged_separately(ctx) {
                anodizer_core::entry_gate::artifact_gate_with(
                    ctx,
                    crate_name,
                    anodizer_core::entry_gate::gate_reads_version(&skip),
                    false,
                    |render| skip.try_evaluates_to_true(render),
                )
            } else {
                skip.try_evaluates_to_true(|s| ctx.render_template(s))
            }
            .with_context(|| {
                format!("evaluate skip expression for checksum globally for crate {crate_name}")
            })?;
        if skipped {
            return Ok(Some("defaults.checksum.skip is true".to_string()));
        }
    }
    let own = ctx
        .config
        .find_crate(crate_name)
        .and_then(|c| c.checksum.as_ref())
        .and_then(|c| c.skip.clone());
    if let Some(skip) = own {
        let scope = own_crate_scope_if_tagged(ctx, crate_name)?;
        if skip
            .try_evaluates_to_true(|s| scope.render_template(s))
            .with_context(|| {
                format!("evaluate skip expression for checksum for crate {crate_name}")
            })?
        {
            return Ok(Some(format!(
                "checksum.skip of crate '{crate_name}' is true"
            )));
        }
    }
    Ok(None)
}

/// Fail when a package of the dist was signed again and a checksum file in
/// the registry is still the one the build wrote: it names a digest no
/// published package has. `written` holds the files this run wrote. A dry
/// run warns `a real run fails here: …` with the same text and goes on.
fn refuse_stale_checksums(ctx: &mut Context, written: &[PathBuf]) -> Result<()> {
    let rewritten = ctx.package_sign.rewritten.len();
    if rewritten == 0 {
        return Ok(());
    }
    let selected = ctx.options.selected_crates.clone();
    let crates: Vec<String> = ctx
        .config
        .selected_crates(&selected)
        .into_iter()
        .map(|c| c.name.clone())
        .collect();
    let stale: Vec<(PathBuf, String)> = ctx
        .artifacts
        .all()
        .iter()
        .filter(|a| {
            a.kind == ArtifactKind::Checksum
                && crates.contains(&a.crate_name)
                && !written.contains(&a.path)
        })
        .map(|a| (a.path.clone(), a.crate_name.clone()))
        .collect();
    let Some((_, crate_name)) = stale.first() else {
        return Ok(());
    };
    let why = skipped_by(ctx, crate_name)?.unwrap_or_else(|| {
        format!("the checksum config of crate '{crate_name}' no longer writes a file of that name")
    });
    let message = format!(
        "checksum: {} still {} the digests the build recorded, and this run signed {} again and \
         did not write {} again: {why}. Change that for the publish run, so it writes the \
         checksums again.",
        stale
            .iter()
            .map(|(path, _)| anodizer_core::path_util::display_path(path))
            .collect::<Vec<_>>()
            .join(", "),
        if stale.len() == 1 { "names" } else { "name" },
        anodizer_core::text::count_noun(rewritten, "package", "packages"),
        if stale.len() == 1 { "it" } else { "them" },
    );
    // A dry run rehearses the stages after this one too, as the
    // package-sign stage's own dry run does.
    if ctx.is_dry_run() {
        ctx.logger("checksum")
            .warn(&format!("a real run fails here: {message}"));
        return Ok(());
    }
    Err(anyhow::anyhow!(message))
}

// Run helpers

/// Pull global checksum defaults from `defaults.checksum`, applying the
/// global `skip:` gate. Returns `None` when the stage is globally skipped
/// (caller should early-return Ok).
fn load_global_defaults(
    ctx: &mut Context,
    log: &StageLogger,
) -> Result<Option<GlobalChecksumDefaults>> {
    let global_skip = ctx
        .config
        .defaults
        .as_ref()
        .and_then(|d| d.checksum.as_ref())
        .and_then(|c| c.skip.clone());
    let per_crate_skip = global_skip
        .clone()
        .filter(|s| s.is_template() && anodizer_core::crate_scope::crates_tagged_separately(ctx));
    if per_crate_skip.is_none() && ctx.skip_with_log(&global_skip, log, "checksum globally")? {
        return Ok(None);
    }

    let global_cksum = ctx
        .config
        .defaults
        .as_ref()
        .and_then(|d| d.checksum.as_ref());

    // Defaults policy: route every default through the resolved_*() accessors
    // on ChecksumConfig so the "what's the default?" answer lives in exactly
    // one place (see lazy-vs-eager defaults policy).
    Ok(Some(GlobalChecksumDefaults {
        algorithm: global_cksum
            .map(|c| c.resolved_algorithm().to_string())
            .unwrap_or_else(|| ChecksumConfig::DEFAULT_ALGORITHM.to_string()),
        name_template: global_cksum.and_then(|c| c.name_template.clone()),
        extra_files: global_cksum.and_then(|c| c.extra_files.clone()),
        templated_extra_files: global_cksum.and_then(|c| c.templated_extra_files.clone()),
        ids: global_cksum.and_then(|c| c.ids.clone()),
        split: global_cksum.and_then(|c| c.split),
        split_format: global_cksum.and_then(|c| c.split_format),
    }))
}

/// Validate the global algorithm and every per-crate override.
/// Fails fast so a typo (`algorithm: sha257`) is reported before build/archive
/// run, not at the first `hash_file` call.
fn validate_all_algorithms(global_algorithm: &str, crates: &[&CrateConfig]) -> Result<()> {
    validate_algorithm(global_algorithm)?;
    for crate_cfg in crates {
        if let Some(alg) = crate_cfg
            .checksum
            .as_ref()
            .and_then(|c| c.algorithm.as_deref())
        {
            validate_algorithm(alg)
                .with_context(|| format!("checksum: crate '{}'", crate_cfg.name))?;
        }
    }
    Ok(())
}

/// Merge per-crate checksum overrides with global defaults.
fn resolve_per_crate_config(
    crate_cfg: &CrateConfig,
    globals: &GlobalChecksumDefaults,
) -> ResolvedChecksumConfig {
    let crate_cksum = crate_cfg.checksum.as_ref();
    ResolvedChecksumConfig {
        algorithm: crate_cksum
            .and_then(|c| c.algorithm.clone())
            .unwrap_or_else(|| globals.algorithm.clone()),
        name_template: crate_cksum
            .and_then(|c| c.name_template.clone())
            .or_else(|| globals.name_template.clone()),
        extra_files: crate_cksum
            .and_then(|c| c.extra_files.clone())
            .or_else(|| globals.extra_files.clone()),
        templated_extra_files: crate_cksum
            .and_then(|c| c.templated_extra_files.clone())
            .or_else(|| globals.templated_extra_files.clone()),
        ids_filter: crate_cksum
            .and_then(|c| c.ids.clone())
            .or_else(|| globals.ids.clone()),
        split: crate_cksum
            .and_then(|c| c.split)
            .or(globals.split)
            .unwrap_or(false),
        split_format: crate_cksum
            .and_then(|c| c.split_format)
            .or(globals.split_format)
            .unwrap_or_default(),
    }
}

/// Gather checksummable artifacts for one crate: every registered PRIMARY
/// subject artifact, filtered by `ids`, plus synthetic entries derived from
/// `extra_files` and `templated_extra_files`. An attestation output is left
/// to the refresh after signing (`refresh_combined_checksums`). Source-of-truth for "what gets
/// hashed" is `checksummable_subject_kinds()` — the primary subject taxonomy
/// that EXCLUDES every derived sidecar (Checksum/Signature/Certificate/
/// Metadata). Driving from the subject set (not `release_uploadable_kinds()`,
/// which legitimately contains those sidecars as upload targets) makes a
/// checksum-of-a-signature (`X.sig.sha256`) — and thus the recursive
/// sha256.sig.sha256 chain — unrepresentable by construction.
fn collect_source_artifacts(
    ctx: &mut Context,
    log: &StageLogger,
    crate_cfg: &CrateConfig,
    resolved: &ResolvedChecksumConfig,
    dist: &Path,
    seen_extra_paths: &mut std::collections::HashSet<PathBuf>,
) -> Result<Vec<Artifact>> {
    let crate_name = &crate_cfg.name;
    let mut source_artifacts: Vec<Artifact> = Vec::new();

    for kind in anodizer_core::artifact::checksummable_subject_kinds()
        .iter()
        .copied()
    {
        let artifacts = ctx
            .artifacts
            .by_kind_and_crate(kind, crate_name)
            .into_iter()
            // A directory bundle (the macOS `.app`) shares ArtifactKind::Installer
            // with `.msi`/`.exe` but cannot be hashed as a file; the `.dmg`/`.pkg`
            // wrapping it remain checksum subjects.
            .filter(|a| !anodizer_core::artifact::is_directory_bundle_artifact(a))
            // An attestation output already in the registry (a publish-only
            // run over a dist a build attested) is written again or removed
            // by the attest stage, which runs after this one, so its bytes
            // here are not the ones the release holds. The refresh after
            // signing lists it, as it does in the run that first writes it.
            .filter(|a| {
                !anodizer_core::dist::ATTESTATION_OUTPUT_META
                    .iter()
                    .any(|key| a.metadata.contains_key(*key))
            })
            .cloned();
        if resolved.ids_filter.is_some() {
            source_artifacts
                .extend(artifacts.filter(|a| matches_id_filter(a, resolved.ids_filter.as_deref())));
        } else {
            source_artifacts.extend(artifacts);
        }
    }

    if let Some(ref specs) = resolved.extra_files {
        let resolved_efs = resolve_extra_files(specs, log)?;
        for ef in resolved_efs {
            if !seen_extra_paths.insert(ef.path.clone()) {
                continue;
            }
            let mut metadata = HashMap::from([("extra_file".to_string(), "true".to_string())]);
            if let Some(tmpl) = ef.name_template {
                metadata.insert("extra_name_template".to_string(), tmpl);
            }
            let name = ef
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            source_artifacts.push(Artifact {
                // Synthetic extra-file checksum sources are not archive
                // artifacts; tag them as UploadableFile so downstream stages
                // don't accidentally treat them like build outputs.
                kind: ArtifactKind::UploadableFile,
                name,
                path: ef.path,
                target: None,
                crate_name: crate_name.clone(),
                metadata,
                size: None,
            });
        }
    }

    if let Some(ref tpl_specs) = resolved.templated_extra_files
        && !tpl_specs.is_empty()
    {
        let rendered = anodizer_core::templated_files::process_templated_extra_files(
            tpl_specs, ctx, dist, "checksum",
        )?;
        for (path, dst_name) in rendered {
            if !seen_extra_paths.insert(path.clone()) {
                continue;
            }
            let metadata = HashMap::from([("extra_file".to_string(), "true".to_string())]);
            source_artifacts.push(Artifact {
                kind: ArtifactKind::UploadableFile,
                name: dst_name,
                path,
                target: None,
                crate_name: crate_name.clone(),
                metadata,
                size: None,
            });
        }
    }

    Ok(source_artifacts)
}

/// Split mode writes one sidecar per source artifact. If the user supplies a
/// name_template that doesn't reference `ArtifactName` (or another
/// per-artifact variable) every sidecar resolves to the same path and the
/// last write silently overwrites the rest. Refuse upfront.
fn validate_split_name_template(
    resolved: &ResolvedChecksumConfig,
    source_count: usize,
    crate_name: &str,
) -> Result<()> {
    if resolved.split
        && let Some(tmpl) = &resolved.name_template
        && !tmpl.contains("ArtifactName")
        && source_count > 1
    {
        bail!(
            "checksum: split mode requires the name_template to reference \
             {{{{ ArtifactName }}}} (or another per-artifact variable) so each \
             sidecar writes to a distinct path; got name_template = {:?} for \
             crate '{}'",
            tmpl,
            crate_name
        );
    }
    Ok(())
}

/// Hash one artifact, returning a zero-filled placeholder of the correct
/// length for non-existent dry-run paths.
fn compute_artifact_hash(
    artifact: &Artifact,
    algorithm: &str,
    crate_name: &str,
    dry_run: bool,
    log: &StageLogger,
) -> Result<String> {
    if dry_run && !artifact.path.exists() {
        log.verbose(&format!(
            "(dry-run) skipped hash — non-existent {}",
            anodizer_core::path_util::display_path(&artifact.path)
        ));
        let hash_len = hash_hex_len(algorithm);
        Ok("0".repeat(hash_len))
    } else {
        hash_file(&artifact.path, algorithm).with_context(|| {
            format!(
                "checksum: hashing {} for crate {crate_name}",
                anodizer_core::path_util::display_path(&artifact.path)
            )
        })
    }
}

/// Render the display name for an artifact in a combined-file line.
/// `extra_name_template` lets users alias an extra file under a different
/// name; default falls back to the raw filename.
pub(crate) fn resolve_checksum_display_name(
    ctx: &Context,
    artifact: &Artifact,
    filename: &str,
    artifact_ext: &str,
    algorithm: &str,
) -> Result<String> {
    if let Some(tmpl) = artifact.metadata.get("extra_name_template") {
        let mut vars = ctx.template_vars().clone();
        vars.set("ArtifactName", filename);
        vars.set("ArtifactExt", artifact_ext);
        // `Algorithm` parity with the sidecar name_template path — users
        // writing `{{ .ArtifactName }}.{{ .Algorithm }}` in extra_files
        // name_template expect it available here too.
        vars.set("Algorithm", algorithm);
        anodizer_core::template::render(tmpl, &vars).with_context(|| {
            format!("checksum: render extra_name_template '{tmpl}' for {filename}")
        })
    } else {
        Ok(filename.to_string())
    }
}

/// Compute the on-disk sidecar path for split mode.
/// `<artifact>.<algorithm>` when no name_template is set; otherwise renders
/// the template with `ArtifactName`/`ArtifactExt`/`Algorithm` vars.
/// Sidecars are placed in dist.
fn resolve_sidecar_path(
    ctx: &Context,
    artifact: &Artifact,
    name_template: Option<&str>,
    filename: &str,
    artifact_ext: &str,
    algorithm: &str,
    dist: &Path,
) -> Result<PathBuf> {
    if let Some(tmpl) = name_template {
        let mut vars = ctx.template_vars().clone();
        vars.set("ArtifactName", filename);
        vars.set("ArtifactExt", artifact_ext);
        vars.set("Algorithm", algorithm);
        let rendered = anodizer_core::template::render(tmpl, &vars).with_context(|| {
            format!(
                "checksum: render split name_template for {}",
                anodizer_core::path_util::display_path(&artifact.path)
            )
        })?;
        Ok(dist.join(rendered))
    } else {
        Ok(dist.join(format!("{}.{}", filename, algorithm)))
    }
}

/// Hash every source artifact, build combined-file lines, and (in split
/// mode) emit one sidecar per artifact. Returns
/// `(combined_lines, sidecar_artifacts, artifact_checksums)`.
/// `artifact_checksums` is `(path, algo, hex_hash)` used downstream by
/// `propagate_checksum_metadata`.
#[allow(clippy::type_complexity)]
fn hash_and_emit_sidecars(
    ctx: &mut Context,
    log: &StageLogger,
    source_artifacts: &[Artifact],
    resolved: &ResolvedChecksumConfig,
    dist: &Path,
    dry_run: bool,
) -> Result<(Vec<String>, Vec<Artifact>, Vec<(PathBuf, String, String)>)> {
    let mut combined_lines: Vec<String> = Vec::new();
    let mut new_sidecars: Vec<Artifact> = Vec::new();
    // (artifact_path, algorithm, hex-hash). algorithm + bare hash kept
    // separate so callers can write both `Checksum = algo:hash` (legacy) and
    // `<algo> = hash` (publisher-friendly, the per-artifact
    // metadata convention).
    let mut artifact_checksums: Vec<(PathBuf, String, String)> = Vec::new();

    for artifact in source_artifacts {
        let hash = compute_artifact_hash(
            artifact,
            &resolved.algorithm,
            &artifact.crate_name,
            dry_run,
            log,
        )?;

        artifact_checksums.push((
            artifact.path.clone(),
            resolved.algorithm.clone(),
            hash.clone(),
        ));

        // Non-UTF8 filenames produce a lossy display rather than a sentinel
        // string. Any filename anodizer wrote is UTF-8; this only triggers
        // for user-supplied paths. Lossy gives the user something searchable
        // instead of collapsing every problematic name to one bucket.
        let filename_owned = artifact
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| artifact.path.display().to_string());
        let filename = filename_owned.as_str();

        let artifact_ext = artifact.ext();
        let artifact_ext = artifact_ext.as_str();
        let checksum_name = resolve_checksum_display_name(
            ctx,
            artifact,
            filename,
            artifact_ext,
            &resolved.algorithm,
        )?;

        combined_lines.push(format_checksum_line(&hash, &checksum_name));

        if resolved.split {
            let sidecar_path = resolve_sidecar_path(
                ctx,
                artifact,
                resolved.name_template.as_deref(),
                filename,
                artifact_ext,
                &resolved.algorithm,
                dist,
            )?;

            // `bare` writes only the raw hex hash (no filename, no trailing
            // newline); `coreutils` writes
            // `<hash>  <filename>\n` so the sidecar verifies with `shasum -c`.
            if !dry_run {
                let mut sidecar_file = File::create(&sidecar_path).with_context(|| {
                    format!(
                        "checksum: create sidecar {}",
                        anodizer_core::path_util::display_path(&sidecar_path)
                    )
                })?;
                match resolved.split_format {
                    ChecksumSplitFormat::Bare => write!(sidecar_file, "{}", hash),
                    ChecksumSplitFormat::Coreutils => {
                        writeln!(
                            sidecar_file,
                            "{}",
                            format_checksum_line(&hash, &checksum_name)
                        )
                    }
                }
                .with_context(|| {
                    format!(
                        "checksum: write sidecar {}",
                        anodizer_core::path_util::display_path(&sidecar_path)
                    )
                })?;
            }

            log.verbose(&format!(
                "{}{} → {} ({})",
                if dry_run { "(dry-run) " } else { "" },
                anodizer_core::path_util::display_path(&artifact.path),
                anodizer_core::path_util::display_path(&sidecar_path),
                resolved.algorithm
            ));

            let sidecar_name = sidecar_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| sidecar_path.display().to_string());
            new_sidecars.push(Artifact {
                kind: ArtifactKind::Checksum,
                name: sidecar_name,
                path: sidecar_path,
                target: artifact.target.clone(),
                crate_name: artifact.crate_name.clone(),
                metadata: HashMap::from([
                    ("algorithm".to_string(), resolved.algorithm.clone()),
                    // The checksum-of extra — the path of the
                    // artifact this checksum is for.
                    (
                        anodizer_core::dist::CHECKSUM_OF_META.to_string(),
                        artifact.path.to_string_lossy().into_owned(),
                    ),
                ]),
                size: None,
            });
        }
    }

    sort_checksum_lines(&mut combined_lines);

    Ok((combined_lines, new_sidecars, artifact_checksums))
}
