//! The crates that share one release: grouping them by repository and tag,
//! and listing each one's assets on the one release.

use std::path::{Path, PathBuf};

use anodizer_core::context::Context;
use anodizer_core::crate_scope::CrateScope;
use anodizer_core::release_tag::resolve_release_tag;
use anyhow::Result;

use crate::entries::assemble_artifact_entries;
use crate::flags::resolve_skip_upload;
use crate::resolve_release_repo;
use crate::run::record_release_skip;

/// One asset: its file and the name it is uploaded under, when that is not
/// the file's own name.
type Entry = (PathBuf, Option<String>);

/// The crates whose releases are one release: those naming the same
/// repository under the same tag. GitHub holds one release per tag, so the
/// first crate's release is created and published once, carrying every
/// crate's assets.
pub(crate) struct ReleaseGroup {
    key: Option<(String, String, String)>,
    pub(crate) owner: anodizer_core::config::CrateConfig,
    pub(crate) tag: String,
    pub(crate) siblings: Vec<anodizer_core::config::CrateConfig>,
    /// The owner's release-level values, rendered in its own scope.
    values: serde_json::Map<String, serde_json::Value>,
}

/// Group the selected `crates` into the releases the run makes, in the
/// order the first crate of each appears. A crate whose release the config
/// skips is reported and recorded here, and takes no part. A crate whose
/// release block sets a release-level field differently from the first
/// crate of its release, each value rendered in its own crate's scope, is
/// refused before any release is made.
pub(crate) fn plan_releases(
    ctx: &mut Context,
    crates: &[anodizer_core::config::CrateConfig],
    log: &anodizer_core::log::StageLogger,
) -> Result<Vec<ReleaseGroup>> {
    let quiet =
        anodizer_core::log::StageLogger::new("release", anodizer_core::log::Verbosity::Quiet);
    let mut groups: Vec<ReleaseGroup> = Vec::new();
    for crate_cfg in crates {
        let Some(release_cfg) = crate_cfg.release.as_ref() else {
            continue;
        };
        if let Some(reason) =
            anodizer_core::crate_scope::release_skipped_by_config(ctx, &crate_cfg.name)?
        {
            log.status(&reason);
            record_release_skip(ctx, &crate_cfg.name);
            continue;
        }
        let tag = resolve_release_tag(ctx, crate_cfg, release_cfg.tag.as_deref())?;
        let (repo, values) = {
            let scope = CrateScope::anchor(ctx, crate_cfg, &tag, &quiet);
            let values = release_cfg.release_level_values(&|t| scope.render_template(t).ok());
            (
                resolve_release_repo(release_cfg, scope.token_type, &scope)?,
                values,
            )
        };
        // The tag is compared as written: GitHub tags are case-sensitive.
        let key = repo.map(|r| {
            (
                r.owner.to_ascii_lowercase(),
                r.name.to_ascii_lowercase(),
                tag.clone(),
            )
        });
        match groups.iter_mut().find(|g| key.is_some() && g.key == key) {
            Some(group) => {
                let differing = anodizer_core::config::ReleaseConfig::differing_release_levels(
                    &group.values,
                    &values,
                );
                let release = format!("release {tag}");
                if !differing.is_empty() {
                    anyhow::bail!(
                        "release: {}",
                        anodizer_core::config::ReleaseConfig::shared_release_conflict(
                            &group.owner.name,
                            &group.values,
                            &crate_cfg.name,
                            &values,
                            &release,
                            &differing,
                            &|krate, field| ctx.config.release_taken_from_top_level(krate, field),
                        )
                    );
                }
                if let Some(conflict) =
                    anodizer_core::config::ReleaseConfig::shared_release_checksum_conflict(
                        &group.owner.name,
                        ctx.config.checksum_algorithm_of(&group.owner),
                        &crate_cfg.name,
                        ctx.config.checksum_algorithm_of(crate_cfg),
                        &release,
                    )
                {
                    anyhow::bail!("release: {conflict}");
                }
                group.siblings.push(crate_cfg.clone());
            }
            None => groups.push(ReleaseGroup {
                key,
                owner: crate_cfg.clone(),
                tag,
                siblings: Vec::new(),
                values,
            }),
        }
    }
    Ok(groups)
}

/// The assets one crate puts on a shared release, and whether its own
/// `skip_upload` keeps them off.
pub(crate) struct CrateAssets {
    pub(crate) crate_name: String,
    pub(crate) skip_upload: bool,
    pub(crate) entries: Vec<Entry>,
    /// The text each of the crate's templated extra files rendered to, by
    /// its path: two crates rendering one `dst` write one path, so what the
    /// file holds after both is no answer to whether they agree.
    pub(crate) rendered: std::collections::BTreeMap<PathBuf, String>,
}

/// The assets of each of `siblings`, each read in its own crate's scope: its
/// own `ids:`, `exclude:`, `extra_files:`, `templated_extra_files:`,
/// `include_meta:` and `skip_upload:`.
pub(crate) fn sibling_assets(
    ctx: &mut Context,
    log: &anodizer_core::log::StageLogger,
    siblings: &[anodizer_core::config::CrateConfig],
    owner: &str,
    tag: &str,
) -> Result<Vec<CrateAssets>> {
    let quiet =
        anodizer_core::log::StageLogger::new("release", anodizer_core::log::Verbosity::Quiet);
    let mut out = Vec::new();
    for sibling in siblings {
        let Some(release_cfg) = sibling.release.as_ref() else {
            continue;
        };
        log.status(&format!(
            "crate '{}' shares the release {tag} of crate '{owner}'",
            sibling.name
        ));
        let mut scope = CrateScope::anchor(ctx, sibling, tag, &quiet);
        let ctx: &mut Context = &mut scope;
        let skip_upload = resolve_skip_upload(ctx, release_cfg, &sibling.name)?;
        let assembled = assemble_artifact_entries(
            ctx,
            log,
            sibling,
            release_cfg,
            release_cfg.ids.as_ref(),
            release_cfg.exclude.as_ref(),
            release_cfg.resolved_include_meta(),
        )?;
        out.push(CrateAssets {
            crate_name: sibling.name.clone(),
            skip_upload,
            entries: assembled.entries,
            rendered: assembled.rendered,
        });
    }
    Ok(out)
}

/// The assets the release uploads, and the crates whose assets those are.
///
/// A crate whose `skip_upload` holds keeps its assets off. When every crate
/// skips, the first crate's list is returned with no uploading crate, so
/// the release reports the uploads it skips. An asset name two crates both
/// produce is uploaded once when both files hold the same bytes, and is an
/// error naming both crates and the name when they differ, since a release
/// holds one asset per name.
pub(crate) fn merge_release_assets(
    log: &anodizer_core::log::StageLogger,
    tag: &str,
    mut crates: Vec<CrateAssets>,
) -> Result<(Vec<Entry>, Vec<String>)> {
    if crates.iter().all(|c| c.skip_upload) {
        let first = crates.into_iter().next().map(|c| c.entries);
        return Ok((first.unwrap_or_default(), Vec::new()));
    }
    if crates.len() == 1 {
        let only = crates.remove(0);
        return Ok((only.entries, vec![only.crate_name]));
    }
    let mut entries: Vec<Entry> = Vec::new();
    let mut owners: std::collections::HashMap<String, (String, PathBuf, Option<String>)> =
        std::collections::HashMap::new();
    let mut uploading = Vec::new();
    for assets in crates {
        if assets.skip_upload {
            log.status(&format!(
                "crate '{}' sets skip_upload, so its assets stay off the release {tag}",
                assets.crate_name
            ));
            continue;
        }
        for (path, name) in assets.entries {
            let asset = crate::forge::asset_file_name(&path, name.as_deref());
            let text = assets.rendered.get(&path).cloned();
            match owners.get(&asset) {
                None => {
                    owners.insert(asset, (assets.crate_name.clone(), path.clone(), text));
                    entries.push((path, name));
                }
                Some((first, first_path, first_text))
                    if *first != assets.crate_name
                        && !same_content(
                            (first_path, first_text.as_deref()),
                            (&path, text.as_deref()),
                        ) =>
                {
                    let from = if *first_path == path {
                        format!(
                            "rendered to different text at {}",
                            anodizer_core::path_util::display_path(&path)
                        )
                    } else {
                        format!(
                            "from different files ({} and {})",
                            anodizer_core::path_util::display_path(first_path),
                            anodizer_core::path_util::display_path(&path)
                        )
                    };
                    anyhow::bail!(
                        "release: crates '{first}' and '{}' both put an asset named '{asset}' \
                         on the release {tag} {from}; a release holds one asset per name, so \
                         rename one (its `name_template` or `dst`) or list it in one crate's \
                         release only",
                        assets.crate_name,
                    );
                }
                Some(_) => {}
            }
        }
        uploading.push(assets.crate_name);
    }
    Ok((entries, uploading))
}

/// Whether two assets hold the same bytes, each read from the text it
/// rendered to when it is a templated file, else from its file: one path
/// with no rendered text, or two files of the same length and content. A
/// file that cannot be read differs.
fn same_content(a: (&Path, Option<&str>), b: (&Path, Option<&str>)) -> bool {
    match (a, b) {
        ((_, Some(x)), (_, Some(y))) => x == y,
        ((path, Some(text)), (other, None)) | ((other, None), (path, Some(text))) => {
            path == other || std::fs::read(other).is_ok_and(|bytes| bytes == text.as_bytes())
        }
        ((a, None), (b, None)) => same_bytes(a, b),
    }
}

/// Whether two asset files hold the same bytes: one path, or two files of
/// the same length and content. A file that cannot be read differs.
fn same_bytes(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    let len = |p: &Path| std::fs::metadata(p).map(|m| m.len()).ok();
    match (len(a), len(b)) {
        (Some(x), Some(y)) if x == y => {}
        _ => return false,
    }
    matches!((std::fs::read(a), std::fs::read(b)), (Ok(x), Ok(y)) if x == y)
}

#[cfg(test)]
mod tests;
