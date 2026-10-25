//! The files one crate's release uploads.

use anodizer_core::artifact::{ArtifactKind, matches_id_filter};
use anodizer_core::context::Context;
use anyhow::Result;

use crate::release_body::collect_extra_files;

/// Collect the full set of `(path, Option<custom_name>)` entries to upload as
/// release assets for one crate.
///
/// Composition order:
///
/// 1. Uploadable artifacts produced by upstream stages, filtered by
///    `ids_filter` and the crate name (`release_uploadable_kinds()` +
///    optional `Metadata` when `include_meta`).
/// 2. `refresh_combined_checksums` updates combined sidecars in-place so
///    they include signatures/artifacts added after the checksum stage ran.
/// 3. `release.extra_files` glob patterns expand and append (with their
///    optional `name_template` honored).
/// 4. `release.templated_extra_files` are rendered into the dist dir and
///    appended with their `dst` name as the custom_name.
/// 5. `include_meta: true` appends `metadata.json` (only the Metadata kind,
///    never anodizer's local `artifacts.json` dist manifest).
// One private helper for the release-entry assembly; the ids/exclude/meta/
// dry-run knobs are each a distinct filter the single caller threads through,
// and a params struct would only relocate the same fields.
#[allow(clippy::too_many_arguments)]
pub(crate) fn assemble_artifact_entries(
    ctx: &mut Context,
    log: &anodizer_core::log::StageLogger,
    crate_cfg: &anodizer_core::config::CrateConfig,
    release_cfg: &anodizer_core::config::ReleaseConfig,
    ids_filter: Option<&Vec<String>>,
    exclude_filter: Option<&Vec<String>>,
    include_meta: bool,
    dry_run: bool,
) -> Result<Vec<(std::path::PathBuf, Option<String>)>> {
    // The id-filtered set BEFORE exclude, so an exclude that drops every
    // remaining asset can be distinguished from an ids filter that already
    // matched nothing.
    let pre_exclude = collect_release_upload_candidates(
        ctx,
        &crate_cfg.name,
        ids_filter.map(Vec::as_slice),
        None,
        include_meta,
    )
    .len();

    let mut artifact_entries: Vec<(std::path::PathBuf, Option<String>)> =
        collect_release_upload_candidates(
            ctx,
            &crate_cfg.name,
            ids_filter.map(Vec::as_slice),
            exclude_filter.map(Vec::as_slice),
            include_meta,
        );

    if let Some(ids) = ids_filter {
        if artifact_entries.is_empty() {
            log.warn(&format!(
                "filter{} matched zero artifacts for crate '{}' \
                 (the release will be created with no uploaded files; check \
                 the ids match a configured build/archive id)",
                anodizer_core::target::ids_clause(Some(ids)),
                crate_cfg.name
            ));
        } else {
            log.verbose(&format!(
                "filter{} selected {} for crate '{}'",
                anodizer_core::target::ids_clause(Some(ids)),
                anodizer_core::text::count_noun(artifact_entries.len(), "artifact", "artifacts"),
                crate_cfg.name
            ));
        }
    }

    if anodizer_core::artifact::exclude_filter_eliminated_all(
        exclude_filter.map(Vec::as_slice),
        pre_exclude,
        artifact_entries.len(),
    ) {
        log.warn(&format!(
            "exclude filter {} dropped all {} for crate '{}' \
             (the release will be created with no uploaded files; check that the globs \
             match asset file names without their directories)",
            anodizer_core::text::bracketed(exclude_filter.map(Vec::as_slice).unwrap_or_default()),
            anodizer_core::text::count_noun(pre_exclude, "candidate asset", "candidate assets"),
            crate_cfg.name
        ));
    }

    // Refresh combined checksum files before
    // upload so they include signatures/artifacts added after the checksum
    // stage ran.
    anodizer_stage_checksum::refresh_combined_checksums(ctx, dry_run)?;

    // The refresh above rewrites `checksums.txt`, so the signature the sign
    // stage produced now certifies stale bytes. Re-sign the combined checksums
    // in place before upload so the uploaded `checksums.txt.sig` matches the
    // uploaded `checksums.txt` — otherwise verify-release's crypto gate fails
    // BAD and blocks the one-way-door submitters. No-op when checksum signing
    // is not configured or the signature consumers are deselected.
    anodizer_stage_sign::resign_combined_checksums(ctx, dry_run)?;

    if let Some(extra_specs) = &release_cfg.extra_files {
        let extra = collect_extra_files(extra_specs, ctx)?;
        artifact_entries.extend(extra);
    }

    // Rendered templated_extra_files are written to the shared dist
    // directory. If multiple release configs use the same dst name, later
    // writes will overwrite earlier ones — callers should ensure dst names
    // are unique across configs.
    if let Some(ref tpl_specs) = release_cfg.templated_extra_files
        && !tpl_specs.is_empty()
    {
        let dist_dir = &ctx.config.dist;
        let rendered = anodizer_core::templated_files::process_templated_extra_files(
            tpl_specs, ctx, dist_dir, "release",
        )?;
        for (path, dst_name) in rendered {
            artifact_entries.push((path, Some(dst_name)));
        }
    }

    // Exactly one file: `artifacts.json` is the dist directory's local
    // manifest, recording absolute dist paths and internal artifact
    // bookkeeping that carry no meaning off the producing machine, so it is
    // never a release asset.
    if include_meta {
        let dist_dir = &ctx.config.dist;
        let meta_name = anodizer_core::dist::METADATA_JSON;
        let meta_path = dist_dir.join(meta_name);
        // A dry-run never writes metadata.json (populating dist would block
        // the next real run), so the file's absence there says nothing about
        // the real release — list it as an upload rather than warning.
        if meta_path.exists() || ctx.is_dry_run() {
            artifact_entries.push((meta_path, None));
        } else if ctx.is_strict() {
            anyhow::bail!(
                "include_meta: {} not found at {} (strict mode)",
                meta_name,
                anodizer_core::path_util::display_path(&meta_path)
            );
        } else {
            log.warn(&format!(
                "include_meta file {} not found at {}",
                meta_name,
                anodizer_core::path_util::display_path(&meta_path)
            ));
        }
    }

    Ok(artifact_entries)
}

/// Enumerate the release-upload candidate set for a single crate.
///
/// Source of truth for which artifacts get uploaded to a GitHub/GitLab/Gitea
/// release. The upload set:
/// `release_uploadable_kinds()` plus `Metadata` when `include_meta` is true.
///
/// Filters applied (in order):
/// 1. Kind must be in the release-uploadable set.
/// 2. Crate must match `crate_name`.
/// 3. When `ids` is supplied, `matches_id_filter` is applied.
/// 4. When `exclude` is supplied, an asset whose name matches any glob is
///    dropped (`passes_exclude_filter`); composes with the `ids` filter.
///
/// Returned entries pair each artifact's path with an optional custom
/// destination name — `None` for the ordinary artifact whose registered name
/// is already its basename, `Some(name)` for one that uploads under a
/// different name (a `binary_signs:` output, named after the target's archive
/// stem). Extra-files appending happens at the call site.
///
/// Entries are de-duplicated by that resolved asset name: a `formats: [binary]`
/// target can have its binary signed twice — once as the raw binary by
/// `binary_signs:`, once as the uploadable asset by `signs:` — and the two
/// signatures cover the same bytes under the same name, so the release uploads
/// the first and drops the second rather than failing on a duplicate asset.
pub fn collect_release_upload_candidates(
    ctx: &Context,
    crate_name: &str,
    ids: Option<&[String]>,
    exclude: Option<&[String]>,
    include_meta: bool,
) -> Vec<(std::path::PathBuf, Option<String>)> {
    let mut upload_kinds: Vec<ArtifactKind> =
        anodizer_core::artifact::release_uploadable_kinds().to_vec();
    if include_meta {
        upload_kinds.push(ArtifactKind::Metadata);
    }
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    upload_kinds
        .iter()
        .flat_map(|&kind| {
            ctx.artifacts
                .by_kind_and_crate(kind, crate_name)
                .into_iter()
                // The raw macOS `.app` directory bundle is wrapped into a
                // `.dmg`/`.pkg` (uploaded instead); a directory cannot be a
                // release asset.
                .filter(|a| !anodizer_core::artifact::is_directory_bundle_artifact(a))
                .filter(|a| matches_id_filter(a, ids))
                .filter(|a| anodizer_core::artifact::passes_exclude_filter(a, exclude))
                .map(|a| {
                    (
                        anodizer_core::artifact::upload_asset_name(a),
                        a.path.clone(),
                        anodizer_core::artifact::upload_rename(a),
                    )
                })
                .collect::<Vec<_>>()
        })
        .filter(|(name, _, _)| seen.insert(name.clone()))
        .map(|(_, path, rename)| (path, rename))
        .collect()
}
