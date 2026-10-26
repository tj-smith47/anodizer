use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};

use anodizer_core::artifact::{Artifact, ArtifactKind, matches_id_filter};
use anodizer_core::config::SbomConfig;
use anodizer_core::context::Context;
use anodizer_core::stage::Stage;

use super::*;

pub struct SbomStage;

impl Stage for SbomStage {
    fn name(&self) -> &str {
        "sbom"
    }

    fn run(&self, ctx: &mut Context) -> Result<()> {
        let log = ctx.logger("sbom");

        if ctx.config.sboms.is_empty() {
            log.status("skipped SBOM — none configured");
            return Ok(());
        }

        let dist = ctx.config.dist.clone();
        if !ctx.is_dry_run() {
            std::fs::create_dir_all(&dist).with_context(|| {
                format!(
                    "sbom: failed to create dist dir: {}",
                    anodizer_core::path_util::display_path(&dist)
                )
            })?;
        }

        // Validate ID uniqueness
        let mut seen_ids = std::collections::HashSet::new();
        for cfg in &ctx.config.sboms {
            let id = cfg.resolved_id();
            if !seen_ids.insert(id.to_string()) {
                bail!(
                    "found multiple sboms with the ID '{}', please fix your config",
                    id
                );
            }
        }

        let configs: Vec<SbomConfig> = ctx.config.sboms.clone();
        for (index, sbom_cfg) in configs.iter().enumerate() {
            run_sbom(ctx, &dist, index, sbom_cfg)?;
        }

        Ok(())
    }
}

/// Run a single SBOM config — external command or built-in mode.
fn run_sbom(ctx: &mut Context, dist: &Path, index: usize, sbom_cfg: &SbomConfig) -> Result<()> {
    let log = ctx.logger("sbom");
    let project_name = ctx.config.project_name.clone();
    let version = ctx
        .template_vars()
        .get("Version")
        .cloned()
        .unwrap_or_else(|| "unknown".to_string());

    let id = sbom_cfg.resolved_id();
    let label = anodizer_core::entry_gate::entry_key("sboms", index);

    // Determine if this is a built-in (no external command) or subprocess model
    let use_builtin = sbom_cfg.cmd.is_none() && sbom_cfg.args.is_none();
    // The built-in generator's one document and an external `artifacts: any`
    // document describe the whole project, so they belong to the release
    // owner's run.
    let whole_project = use_builtin || sbom_cfg.resolved_artifacts() == "any";
    if whole_project
        && ctx.skip_repository_level(&log, &anodizer_core::entry_gate::entry_key("sboms", index))
    {
        return Ok(());
    }

    // `skip` is read in the scope a document renders under: the release
    // owner's for a whole-project document, and each subject's own crate in
    // a workspace whose crates tag separately (filtered per subject below).
    // Elsewhere every crate shares the run's scope, so one read decides.
    let per_crate_gate =
        !whole_project && anodizer_core::crate_scope::crates_tagged_separately(ctx);
    if !per_crate_gate {
        let owner = ctx.config.release_owner_crate_name().to_string();
        if !sbom_skip_admits(ctx, sbom_cfg, index, &owner)? {
            log.status(&format!(
                "skipped sboms[{index}] — `skip` condition evaluated truthy"
            ));
            return Ok(());
        }
    }

    // When artifacts != "any", multiple SBOM output documents are
    // unsupported in BOTH modes: each document name is rendered per-artifact
    // and would clobber on collision (and built-in mode would silently
    // truncate to documents[0]). Rejected before the mode dispatch so the
    // built-in path cannot silently ignore explicit user config.
    {
        let artifacts_type = sbom_cfg.resolved_artifacts();
        let documents = sbom_cfg.resolved_documents(artifacts_type);
        if artifacts_type != "any" && documents.len() > 1 {
            anyhow::bail!(
                "{}: multiple SBOM outputs when artifacts={:?} is unsupported",
                label,
                artifacts_type
            );
        }
    }

    if use_builtin {
        // The built-in document describes the whole project, so it is named
        // under the release owner's version.
        let owner = ctx.config.release_owner_crate_name().to_string();
        let mut scope = anodizer_core::crate_scope::own_crate_scope_if_tagged(ctx, &owner)?;
        let ctx: &mut Context = &mut scope;
        let version = ctx
            .template_vars()
            .get("Version")
            .cloned()
            .unwrap_or(version);
        return run_sbom_builtin(ctx, dist, index, sbom_cfg, &project_name, &version);
    }

    let cmd = sbom_cfg.resolved_cmd();
    let artifacts_type = sbom_cfg.resolved_artifacts();

    let documents = sbom_cfg.resolved_documents(artifacts_type);

    let args = sbom_cfg.resolved_args(cmd);

    let env_vars: Vec<(String, String)> = match sbom_cfg.env.as_deref() {
        Some(list) => anodizer_core::config::parse_env_entries(list)
            .with_context(|| "sbom: parse env entries")?,
        None => SbomConfig::default_syft_env_for(cmd, artifacts_type),
    };

    // Filter artifacts from the registry based on artifacts type.
    //
    // For `artifacts: binary` the match covers Binary + UploadableBinary +
    // UniversalBinary, deduped by path, preferring UploadableBinary (binary-like
    // artifact selection).
    // Without this, each per-arch Binary *plus* its UploadableBinary registration
    // would produce its own SBOM at the same path, causing file collisions.
    let matching_artifacts: Vec<SbomSubject> = match artifacts_type {
        "any" => vec![],
        "binary" => {
            let candidates = ctx.artifacts.binary_like_dedup();
            let pre_ids = candidates.len();
            let matched: Vec<SbomSubject> = candidates
                .into_iter()
                .filter(|a| matches_id_filter(a, sbom_cfg.ids.as_deref()))
                .map(|a| {
                    (
                        a.path.clone(),
                        a.metadata.clone(),
                        a.target.clone(),
                        Some(a.kind),
                        Some(a.crate_name.clone()),
                    )
                })
                .collect();
            warn_ids_eliminated_all(
                &log,
                &label,
                sbom_cfg.ids.as_deref(),
                pre_ids,
                matched.len(),
            );
            matched
        }
        _ => {
            let kind = typed_artifact_kind(artifacts_type, &label)?;

            // A macOS `.app` bundle registers as Installer + format=appbundle but
            // is a DIRECTORY never uploaded raw (its `.dmg`/`.pkg` wrapper ships).
            // Excluding it stops syft generating a stray SBOM for an asset that
            // never reaches a release.
            let pre_ids = ctx
                .artifacts
                .all()
                .iter()
                .filter(|a| a.kind == kind)
                .filter(|a| !anodizer_core::artifact::is_directory_bundle_artifact(a))
                .count();
            let matched: Vec<SbomSubject> = ctx
                .artifacts
                .all()
                .iter()
                .filter(|a| a.kind == kind)
                .filter(|a| !anodizer_core::artifact::is_directory_bundle_artifact(a))
                .filter(|a| matches_id_filter(a, sbom_cfg.ids.as_deref()))
                .map(|a| {
                    (
                        a.path.clone(),
                        a.metadata.clone(),
                        a.target.clone(),
                        Some(a.kind),
                        Some(a.crate_name.clone()),
                    )
                })
                .collect();
            warn_ids_eliminated_all(
                &log,
                &label,
                sbom_cfg.ids.as_deref(),
                pre_ids,
                matched.len(),
            );

            if matched.is_empty() {
                ctx.strict_guard(
                    &log,
                    &format!(
                        "skipped SBOM generation — no matching '{}' artifacts found ({})",
                        artifacts_type, label
                    ),
                )?;
                return Ok(());
            }

            matched
        }
    };

    let matching_artifacts = if per_crate_gate {
        let mut kept = Vec::new();
        let mut gated: Vec<String> = Vec::new();
        for subject in matching_artifacts {
            let crate_name = subject.4.clone().unwrap_or_default();
            if sbom_skip_admits(ctx, sbom_cfg, index, &crate_name)? {
                kept.push(subject);
            } else if !gated.contains(&crate_name) {
                gated.push(crate_name);
            }
        }
        for crate_name in &gated {
            anodizer_core::entry_gate::report_crate_skip(
                ctx,
                &log,
                "sbom",
                &anodizer_core::entry_gate::entry_key("sboms", index),
                crate_name,
            );
        }
        if kept.is_empty() && !gated.is_empty() {
            return Ok(());
        }
        kept
    } else {
        matching_artifacts
    };

    if ctx.is_dry_run() {
        if artifacts_type == "any" {
            log.status(&format!(
                "(dry-run) would run '{}' for all artifacts ({})",
                cmd, label
            ));
        } else {
            for (path, _, _, _, _) in &matching_artifacts {
                log.status(&format!(
                    "(dry-run) would run '{}' on {} ({})",
                    cmd,
                    anodizer_core::path_util::display_path(path),
                    label
                ));
            }
        }
        return Ok(());
    }

    let artifact_list: Vec<SbomSubject> = if artifacts_type == "any" {
        vec![(PathBuf::new(), HashMap::new(), None, None, None)]
    } else {
        matching_artifacts
    };

    for (artifact_path, artifact_meta, artifact_target, artifact_kind, artifact_crate) in
        &artifact_list
    {
        // A subject's document renders under the subject's crate; the
        // whole-project `artifacts: any` document under the release owner's.
        let scope_crate = artifact_crate
            .clone()
            .unwrap_or_else(|| ctx.config.release_owner_crate_name().to_string());
        let mut scope = anodizer_core::crate_scope::own_crate_scope_if_tagged(ctx, &scope_crate)?;
        let ctx: &mut Context = &mut scope;
        // The generator runs with `dist` as its working directory, so an
        // artifact that lives outside dist (a build binary under `target/`)
        // must be named absolutely or the tool resolves it against dist and
        // reports a missing file.
        let artifact_rel = if artifact_path.as_os_str().is_empty() {
            String::new()
        } else {
            match artifact_path.strip_prefix(dist) {
                Ok(rel) => rel.display().to_string(),
                Err(_) => std::path::absolute(artifact_path)
                    .unwrap_or_else(|_| artifact_path.to_path_buf())
                    .display()
                    .to_string(),
            }
        };

        let vars = artifact_template_vars(
            ctx,
            artifact_path,
            artifact_meta,
            artifact_target.as_deref(),
            *artifact_kind,
        );

        let mut rendered_docs: Vec<String> = Vec::new();
        for doc_tpl in &documents {
            let rendered = anodizer_core::template::render(doc_tpl, &vars).with_context(|| {
                format!(
                    "{}: failed to render document template '{}'",
                    label, doc_tpl
                )
            })?;
            // Document paths are joined onto `dist/` for both write and
            // artifact registration. An absolute path would silently bypass
            // dist (Path::join discards the base when joined with absolute)
            // and produce an artifact registered at a nonexistent
            // dist/$rendered location. Absolute paths are refused
            // here for the same reason — keep SBOMs inside dist or the
            // checksum/release stages can't find them.
            if Path::new(&rendered).is_absolute() {
                bail!(
                    "{}: rendered document path '{}' is absolute; \
                     SBOM outputs must be relative to the dist directory",
                    label,
                    rendered
                );
            }
            rendered_docs.push(rendered);
        }

        let first_doc = rendered_docs.first().cloned().unwrap_or_default();

        // Each entry renders against the entries before it, so
        // `B={{ .Env.A }}` reads the `A` defined above it, and the
        // arguments read the whole list.
        let mut rendered_env: Vec<(String, String)> = Vec::with_capacity(env_vars.len());
        for (k, v) in &env_vars {
            let rendered_val =
                anodizer_core::template::render(v, &vars.with_env_overlay(&rendered_env))
                    .with_context(|| format!("{}: failed to render env template '{}'", label, v))?;
            rendered_env.push((k.clone(), rendered_val));
        }
        let job_vars = vars.with_env_overlay(&rendered_env);

        let artifact_id = artifact_meta.get("id").map(|s| s.as_str()).unwrap_or("");
        let mut rendered_args: Vec<String> = Vec::with_capacity(args.len());
        for arg in &args {
            let mut s = arg.replace("$artifactID", artifact_id);
            s = s.replace("$artifact", &artifact_rel);
            for (i, doc) in rendered_docs.iter().enumerate() {
                s = s.replace(&format!("$document{}", i), doc);
            }
            s = s.replace("$document", &first_doc);
            let rendered_arg = anodizer_core::template::render(&s, &job_vars)
                .with_context(|| format!("{}: failed to render arg template '{}'", label, s))?;
            rendered_args.push(rendered_arg);
        }

        let mut command = anodizer_core::tool_detect::command_for_env(
            cmd,
            rendered_env.iter().map(|(k, v)| (k, v)),
        );
        command.args(&rendered_args);
        command.current_dir(dist);
        command.env_clear();
        anodizer_core::util::apply_minimal_env(&mut command);
        for (k, v) in &rendered_env {
            command.env(k, v);
        }
        let child_log = log.with_child_env(&command);
        child_log.verbose(&child_log.redact(&format!(
            "running {} {} ({})",
            cmd,
            rendered_args.join(" "),
            label
        )));

        let output = anodizer_core::run::ToolLimit::new(
            cmd.to_string(),
            format!("sboms[{index}].timeout"),
            sbom_cfg.timeout.as_ref(),
            SbomConfig::DEFAULT_TIMEOUT,
        )
        .capture(
            &mut command,
            &child_log,
            &child_log.redact(&format!(
                "cataloging {} for {label}",
                anodizer_core::path_util::display_path(artifact_path)
            )),
        )?;

        if !output.status.success() {
            let stderr = child_log.redact(&String::from_utf8_lossy(&output.stderr));
            bail!("{}: '{}' failed: {}", label, cmd, stderr.trim());
        }

        let mut any_doc_found = false;
        for doc_path in &rendered_docs {
            // Each rendered document path is glob-expanded against `dist`,
            // for the SBOM document path. This lets a
            // user write `documents: ["*.spdx.json"]` and get a separate
            // registered artifact per matched file (e.g.
            // `myproj-1.0.spdx.json`) in place of one artifact whose name
            // is the literal glob pattern:
            // `Name: filepath.Base(match)` (NOT `filepath.Base(path)`).
            let full_pattern = dist.join(doc_path);
            let pattern_str = full_pattern.to_string_lossy().into_owned();
            let entries = glob::glob(&pattern_str).with_context(|| {
                child_log.redact(&format!(
                    "{}: invalid glob pattern '{}' for document",
                    label, pattern_str
                ))
            })?;

            for entry in entries {
                let match_path = entry.with_context(|| {
                    child_log.redact(&format!(
                        "{}: failed to read glob match for '{}'",
                        label, pattern_str
                    ))
                })?;
                if !match_path.exists() {
                    continue;
                }
                // Check the file is non-empty — a zero-byte SBOM is useless
                let file_len = std::fs::metadata(&match_path).map(|m| m.len()).unwrap_or(0);
                if file_len == 0 {
                    bail!(child_log.redact(&format!(
                        "{}: command succeeded but produced empty output file '{}'",
                        label,
                        anodizer_core::path_util::display_path(&match_path)
                    )));
                }
                any_doc_found = true;

                let mut metadata = HashMap::new();
                metadata.insert("sbom_id".to_string(), id.to_string());
                // Subject provenance: the SBOM inherits its subject's
                // verdict record so the release `ids:` filter gives it the
                // same upload verdict as the artifact it catalogs.
                if let Some(kind) = artifact_kind {
                    let (subject_kind, inherited_id) =
                        anodizer_core::artifact::subject_verdict_record(*kind, artifact_meta);
                    if let Some(subject_kind) = subject_kind {
                        metadata.insert(
                            anodizer_core::artifact::SUBJECT_KIND_META.to_string(),
                            subject_kind,
                        );
                    }
                    if let Some(subject_id) = inherited_id {
                        metadata.insert("id".to_string(), subject_id);
                    }
                }

                let name = match_path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                ctx.artifacts.add(Artifact {
                    kind: ArtifactKind::Sbom,
                    name,
                    path: match_path,
                    target: None,
                    // A document about one artifact uploads with that
                    // artifact; the whole-project document has no subject
                    // and uploads with the repository-level artifacts.
                    crate_name: artifact_crate
                        .clone()
                        .unwrap_or_else(|| ctx.config.release_owner_crate_name().to_string()),
                    metadata,
                    size: None,
                });
            }
        }
        if !any_doc_found {
            bail!(child_log.redact(&format!(
                "{}: command '{}' succeeded but produced no output files (expected: {})",
                label,
                cmd,
                anodizer_core::text::bracketed(&rendered_docs)
            )));
        }
    }

    Ok(())
}

/// Built-in SBOM generation using Cargo.lock parsing (CycloneDX/SPDX).
///
/// Iterates the same artifact-filter shape as the external (syft) path:
///
/// * `artifacts: any` (or unset) → one SBOM at the
///   `<project>-<version>.<ext>` legacy filename, no per-artifact template
///   rendering.
/// * `artifacts: archive|binary|source|package|diskimage|installer` →
///   STILL one workspace SBOM at `<project>-<version>.<ext>`, with no per-
///   artifact copies. The built-in output is Cargo.lock-derived (it catalogs
///   the workspace dependency graph), so it is archive-independent; emitting N
///   differently-named copies of identical bytes would only multiply the
///   downstream checksum + signature object count. The matched-artifact scan
///   still does real work: it gates the strict-guard (an `archive` SBOM
///   configured against a build that produced none is a config bug) and the
///   first match supplies the subject verdict record the release `ids:` filter
///   inherits. The emitted document is target-independent (`target: None`) for
///   the same reason — see the registration site below.
pub(crate) fn run_sbom_builtin(
    ctx: &mut Context,
    dist: &Path,
    index: usize,
    sbom_cfg: &SbomConfig,
    project_name: &str,
    version: &str,
) -> Result<()> {
    let log = ctx.logger("sbom");
    let id = sbom_cfg.resolved_id();
    let label = anodizer_core::entry_gate::entry_key("sboms", index);
    let artifacts_type = sbom_cfg.resolved_artifacts();
    let documents = sbom_cfg.resolved_documents(artifacts_type);

    let (format, builtin_extension) = builtin_format_and_extension(&documents);

    if ctx.is_dry_run() {
        log.status(&format!(
            "(dry-run) would generate {} SBOM for {} ({})",
            format, project_name, label
        ));
        return Ok(());
    }

    let project_dir = std::path::absolute(ctx.project_dir()).unwrap_or_else(|_| ctx.project_dir());
    let cargo_lock_path = find_cargo_lock(&project_dir)?;
    let cargo_lock_content = std::fs::read_to_string(&cargo_lock_path).with_context(|| {
        format!(
            "sbom: failed to read Cargo.lock at {}",
            anodizer_core::path_util::display_path(&cargo_lock_path)
        )
    })?;

    let packages = parse_cargo_lock(&cargo_lock_content)?;
    log.status(&format!(
        "parsed {} from Cargo.lock ({})",
        anodizer_core::text::count_noun(packages.len(), "package", "packages"),
        label
    ));

    // Deterministic inputs: the same release tag must produce byte-identical
    // SBOM output across pipeline retries, otherwise GitHub ReleaseAsset
    // rejects the re-upload with `already_exists` (size mismatch).
    //
    // The run's one reproducible date (`Context::reproducible_epoch`), the
    // same value the archives, binaries and docker `created` label carry.
    let timestamp = match ctx
        .reproducible_epoch()?
        .and_then(anodizer_core::sde::rfc3339_utc_from_epoch)
    {
        Some(ts) => ts,
        None => {
            log.warn(&format!(
                "no SOURCE_DATE_EPOCH or commit time for {}; SBOM timestamp will not be reproducible",
                label
            ));
            anodizer_core::sde::resolve_now_with_env(ctx.env_source())?.to_rfc3339()
        }
    };
    let namespace_uuid = deterministic_uuid_from(&format!("{}-{}", project_name, version));

    let extension = builtin_extension;
    let sbom_json = match format {
        "spdx" => generate_spdx(
            project_name,
            version,
            &timestamp,
            &namespace_uuid,
            &packages,
        )?,
        _ => generate_cyclonedx(project_name, version, &timestamp, &packages)?,
    };

    let json_string = serde_json::to_string_pretty(&sbom_json)
        .context("sbom: failed to serialize SBOM to JSON")?;

    // Filter artifacts to write the SBOM next to. Mirrors the external
    // (syft) path's artifact-filter shape so swapping `cmd:` in and out
    // of the config doesn't change the user-visible artifact set.
    let matching_artifacts: Vec<SbomSubject> = match artifacts_type {
        "any" => vec![(PathBuf::new(), HashMap::new(), None, None, None)],
        "binary" => {
            let candidates = ctx.artifacts.binary_like_dedup();
            let pre_ids = candidates.len();
            let matched: Vec<SbomSubject> = candidates
                .into_iter()
                .filter(|a| matches_id_filter(a, sbom_cfg.ids.as_deref()))
                .map(|a| {
                    (
                        a.path.clone(),
                        a.metadata.clone(),
                        a.target.clone(),
                        Some(a.kind),
                        Some(a.crate_name.clone()),
                    )
                })
                .collect();
            warn_ids_eliminated_all(
                &log,
                &label,
                sbom_cfg.ids.as_deref(),
                pre_ids,
                matched.len(),
            );
            matched
        }
        _ => {
            let kind = typed_artifact_kind(artifacts_type, &label)?;
            // A macOS `.app` bundle registers as Installer + format=appbundle but
            // is a DIRECTORY never uploaded raw; skip it so the native SBOM path
            // mirrors the syft path and emits no SBOM for a never-shipped asset.
            let pre_ids = ctx
                .artifacts
                .all()
                .iter()
                .filter(|a| a.kind == kind)
                .filter(|a| !anodizer_core::artifact::is_directory_bundle_artifact(a))
                .count();
            let matched: Vec<SbomSubject> = ctx
                .artifacts
                .all()
                .iter()
                .filter(|a| a.kind == kind)
                .filter(|a| !anodizer_core::artifact::is_directory_bundle_artifact(a))
                .filter(|a| matches_id_filter(a, sbom_cfg.ids.as_deref()))
                .map(|a| {
                    (
                        a.path.clone(),
                        a.metadata.clone(),
                        a.target.clone(),
                        Some(a.kind),
                        Some(a.crate_name.clone()),
                    )
                })
                .collect();
            warn_ids_eliminated_all(
                &log,
                &label,
                sbom_cfg.ids.as_deref(),
                pre_ids,
                matched.len(),
            );
            matched
        }
    };

    if matching_artifacts.is_empty() {
        // Mirror the external path's strict-guard behavior: a configured
        // SBOM that matches zero artifacts is a config bug under strict
        // mode, a silent skip under non-strict.
        ctx.strict_guard(
            &log,
            &format!(
                "skipped SBOM generation — no matching '{}' artifacts found ({})",
                artifacts_type, label
            ),
        )?;
        return Ok(());
    }

    // The built-in (Cargo.lock) generator's output is archive-INDEPENDENT by
    // construction — it catalogs the workspace dependency graph and reads the
    // contents of no archive. Emitting one document per matched artifact
    // would write the SAME bytes to N differently-named files (N redundant
    // checksum + signature objects). So emit ONE workspace SBOM regardless of
    // `artifacts:` mode, named `<project>-<version>.<ext>` (the `any`
    // filename). The matched-artifact scan above still does real work: it
    // gates the strict-guard (an `archive` SBOM configured against a build that
    // produced none is a config bug) and the first matched subject carries the
    // verdict record the release `ids:` filter inherits. External (syft)
    // scanning DOES vary per archive and never reaches this function.
    // Only the first match's metadata + kind are consumed (verdict record /
    // `ids:` inheritance); its `target` is deliberately NOT propagated — the
    // workspace SBOM is target-independent (registered `target: None` below).
    let (_, subject_meta, _subject_target, subject_kind, _) = &matching_artifacts[0];

    let filename = format!("{}-{}.{}", project_name, version, extension);
    let output_path = dist.join(filename);

    std::fs::write(&output_path, &json_string).with_context(|| {
        format!(
            "sbom: failed to write {}",
            anodizer_core::path_util::display_path(&output_path)
        )
    })?;

    let name = output_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    log.status(&format!("wrote {} for {} ({})", name, label, format));

    let mut metadata = HashMap::new();
    metadata.insert("format".to_string(), format.to_string());
    metadata.insert("sbom_id".to_string(), id.to_string());
    // Subject provenance: the SBOM inherits its subject's verdict record so
    // the release `ids:` filter gives it the same upload verdict as the
    // artifact it catalogs.
    if let Some(kind) = subject_kind {
        let (verdict_kind, inherited_id) =
            anodizer_core::artifact::subject_verdict_record(*kind, subject_meta);
        if let Some(verdict_kind) = verdict_kind {
            metadata.insert(
                anodizer_core::artifact::SUBJECT_KIND_META.to_string(),
                verdict_kind,
            );
        }
        if let Some(subject_id) = inherited_id {
            metadata.insert("id".to_string(), subject_id);
        }
    }

    ctx.artifacts.add(Artifact {
        kind: ArtifactKind::Sbom,
        name,
        path: output_path,
        // Target-INDEPENDENT by construction: this document catalogs the
        // workspace dependency graph alone, and every shard of
        // a sharded release produces byte-identical output. Stamping it with
        // `subject_target` would give each shard a different target on the
        // same path, so the per-shard manifest merge's
        // `dedupe_targetless_duplicates` (which only collapses `None`) leaves
        // N copies and the duplicate-path guard rejects them. Subject
        // provenance the `ids:` filter needs is carried in `metadata`.
        target: None,
        crate_name: ctx.config.release_owner_crate_name().to_string(),
        metadata,
        size: None,
    });

    Ok(())
}

/// Whether an `sboms:` entry's `skip` leaves it on for a document of
/// `crate_name`, read in that crate's scope when the crates tag separately.
/// A template that does not render is an error: a silent `false` would skip
/// the document by mistake.
fn sbom_skip_admits(
    ctx: &Context,
    sbom_cfg: &SbomConfig,
    index: usize,
    crate_name: &str,
) -> Result<bool> {
    let label = anodizer_core::entry_gate::entry_key("sboms", index);
    Ok(
        anodizer_core::entry_gate::artifact_gate(ctx, crate_name, sbom_cfg.skip.as_ref(), None)
            .with_context(|| format!("{label}: evaluate skip expression"))?
            .is_active(),
    )
}

/// Environment requirements for the sbom stage: each active `sboms:` entry's
/// generator command (default `syft`) plus env vars referenced by its
/// templated args/env. Entries whose `skip` evaluates true are inert.
pub fn env_requirements(
    ctx: &anodizer_core::context::Context,
) -> Vec<anodizer_core::EnvRequirement> {
    use anodizer_core::env_preflight::template_env_refs;
    let mut out = Vec::new();
    for cfg in &ctx.config.sboms {
        // A templated `skip` of a workspace whose crates tag separately is
        // read per document's crate at run time, so it may leave the entry on
        // for any crate: the requirement counts it as active.
        let skipped = cfg.skip.as_ref().is_some_and(|s| {
            !(s.is_template() && anodizer_core::crate_scope::crates_tagged_separately(ctx))
                && s.try_evaluates_to_true(|tmpl| ctx.render_template(tmpl))
                    .unwrap_or(false)
        });
        if skipped {
            continue;
        }
        out.push(anodizer_core::EnvRequirement::Tool {
            name: cfg.resolved_cmd().to_string(),
        });
        for s in cfg.args.iter().flatten().chain(cfg.env.iter().flatten()) {
            let refs = template_env_refs(s);
            if !refs.is_empty() {
                out.push(anodizer_core::EnvRequirement::EnvAllOf { vars: refs });
            }
        }
    }
    out
}
