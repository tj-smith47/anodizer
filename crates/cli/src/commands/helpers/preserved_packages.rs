//! The check a command makes before it uploads an existing dist through a
//! pipeline that holds no `package-sign` stage.

use anodizer_core::context::Context;
use anodizer_core::log::StageLogger;
use anyhow::Result;
use std::collections::HashSet;
use std::path::Path;

/// Whether `root` holds a `context.json` or `context-<shard>.json` that
/// `anodizer check determinism --preserve-dist` wrote: one carrying
/// `determinism_build: true`.
///
/// `anodizer release --prepare` writes the same file without that field,
/// and so did the determinism check of an anodizer older than the field, so
/// neither dist is refused. A context that cannot be read or parsed counts,
/// so a damaged dist is still checked.
fn holds_determinism_context(root: &Path) -> bool {
    let base = anodizer_core::dist::CONTEXT_JSON;
    let stem = base.strip_suffix(".json").unwrap_or(base);
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return false;
        };
        let named_as_context =
            name == base || (name.starts_with(&format!("{stem}-")) && name.ends_with(".json"));
        if !named_as_context || !entry.path().is_file() {
            return false;
        }
        std::fs::read(entry.path())
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .is_none_or(|context| {
                context.get("determinism_build").and_then(|v| v.as_bool()) == Some(true)
            })
    })
}

/// The refusal for `packages` (display names) of the dist `dist`.
pub(crate) fn awaiting_package_sign_refusal(dist: &Path, packages: &[String]) -> String {
    format!(
        "the release key's signature is not confirmed on {} in the preserved dist {}: {}. \
         A determinism build signs its packages with a throwaway key, and \
         `anodizer release --publish-only` is the command that signs them with the release \
         key; run it over this dist",
        anodizer_core::text::count_noun(packages.len(), "package", "packages"),
        anodizer_core::path_util::display_path(dist),
        packages.join(", ")
    )
}

/// Stop a command that is about to upload the artifacts loaded from `dist`
/// without the `package-sign` stage when a determinism check preserved the
/// dist and a package in it still awaits that stage.
///
/// Every dist root at or one level under `dist` whose context carries the
/// determinism check's marker (`dist` itself, `dist/<crate>/` where crates
/// tag separately) is checked against its own `embedded-signatures.json`. A
/// package awaits the stage when
/// [`anodizer_stage_nfpm::packages_awaiting_package_sign`] names it: one
/// the determinism build signed with its throwaway key, or one whose
/// release-key signature this machine cannot confirm because the key is not
/// here. A dist without the marker (an ordinary built dist, the shards of a
/// `release --split`, a `release --prepare` dist, a dist an anodizer older
/// than the marker preserved) is never refused, and neither is a run whose
/// selected publishers upload no package.
///
/// A dry run prints the refusal as a warning starting `a real run fails
/// here:`, as the `package-sign` stage's own dry run does, and goes on.
///
/// # Errors
///
/// A package awaits the stage (the refusal names each one and `anodizer
/// release --publish-only`), or the stage's decision cannot be made: the
/// record of a dist cannot be read, the source date is malformed.
pub(crate) fn refuse_packages_awaiting_package_sign(
    ctx: &mut Context,
    dist: &Path,
    log: &StageLogger,
) -> Result<()> {
    let project =
        std::path::absolute(ctx.project_dir()).unwrap_or_else(|_| ctx.project_dir().to_path_buf());
    let from_project = |path: &Path| project.join(path);
    let mut awaiting: Vec<String> = Vec::new();
    for root in anodizer_core::dist::layout_roots(dist) {
        if !holds_determinism_context(&root) {
            continue;
        }
        let root = from_project(&root);
        let under_root: HashSet<String> = ctx
            .artifacts
            .all()
            .iter()
            .filter(|a| from_project(&a.path).starts_with(&root))
            .map(|a| a.name().to_string())
            .collect();
        // The stage reads the record of the config's dist and looks each
        // package up by its path under that dist. Each root holds its own
        // record, and the root is handed over spelled as the registry
        // spells the files under it: relative to the project, or whole.
        let registered_relative = ctx
            .artifacts
            .all()
            .iter()
            .any(|a| a.path.is_relative() && from_project(&a.path).starts_with(&root));
        let as_registered = match root.strip_prefix(&project) {
            Ok(relative) if registered_relative => relative.to_path_buf(),
            _ => root.clone(),
        };
        let configured = std::mem::replace(&mut ctx.config.dist, as_registered);
        let found = anodizer_stage_nfpm::packages_awaiting_package_sign(ctx);
        ctx.config.dist = configured;
        for name in found? {
            if under_root.contains(&name) && !awaiting.contains(&name) {
                awaiting.push(name);
            }
        }
    }
    if awaiting.is_empty() {
        return Ok(());
    }
    let refusal = awaiting_package_sign_refusal(dist, &awaiting);
    if ctx.is_dry_run() {
        log.warn(&format!("a real run fails here: {refusal}"));
        return Ok(());
    }
    anyhow::bail!(refusal)
}
