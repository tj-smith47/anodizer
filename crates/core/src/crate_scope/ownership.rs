//! Which crate owns a repository-level publisher entry, and the lines a run
//! prints for an entry owned by a crate it does not release.

use super::*;

/// The crate a repository-level entry that packs the run's artifacts (one
/// npm package, one PyPI project, one homebrew-core formula, one top-level
/// cask) belongs to: the crate whose artifacts it packs.
///
/// - The first of `ids` naming a crate of the repository.
/// - Else the first crate of the repository, in repository order, owning a
///   run artifact that `packs` accepts and `ids` matches
///   ([`crate::artifact::matches_id_filter`]). Inside a publish pass the
///   run's artifacts are the ones the pass set aside as well as its own.
/// - Else, before the builds ran, the first crate with a build this run
///   produces ([`config_packing_owner`]).
/// - Else the release owner.
///
/// A library crate listed before the binary crate therefore never owns a
/// package of the binary crate's archives.
pub fn packing_entry_owner(
    ctx: &Context,
    ids: Option<&[String]>,
    packs: impl Fn(&crate::artifact::Artifact) -> bool,
) -> String {
    packing_entry_owners(ctx, ids, packs)
        .into_iter()
        .next()
        .unwrap_or_else(|| ctx.config.release_owner_crate_name().to_string())
}

/// Every crate of the repository, in repository order, whose artifacts an
/// entry packs, read as [`packing_entry_owner`] reads its first: the crates
/// `ids` names, else the crates owning a packed run artifact, else the
/// crates with a build this run produces. Empty when none is found.
pub fn packing_entry_owners(
    ctx: &Context,
    ids: Option<&[String]>,
    packs: impl Fn(&crate::artifact::Artifact) -> bool,
) -> Vec<String> {
    let repository = ctx.config.repository_universe();
    let named = crates_named_by(&repository, ids);
    if !named.is_empty() {
        return named;
    }
    let ids = ids.filter(|ids| !ids.is_empty());
    let artifacts = run_artifacts(ctx);
    let packed: Vec<String> = repository
        .iter()
        .filter(|c| {
            artifacts.iter().any(|a| {
                a.crate_name == c.name && packs(a) && crate::artifact::matches_id_filter(a, ids)
            })
        })
        .map(|c| c.name.clone())
        .collect();
    if !packed.is_empty() {
        return packed;
    }
    producing_crates(&repository, ids, |krate, build| {
        crate::build_plan::skipped_in(ctx, krate)(build)
    })
}

/// [`packing_entry_owner`] from the config alone, for a reader outside a
/// release run (`tag rollback`'s registry probe): the first of
/// [`config_packing_owners`] for any target, else the release owner.
pub fn config_packing_owner(config: &crate::config::Config, ids: Option<&[String]>) -> String {
    config_packing_owners(config, ids, |_| true)
        .into_iter()
        .next()
        .unwrap_or_else(|| config.release_owner_crate_name().to_string())
}

/// The crates an entry packs, read from the config alone: the crates of
/// the repository `ids` names, else the crates with a build whose `skip:` is
/// not literally true and that compiles a target `packs_target` takes (a
/// build without `targets:` compiles the config's default targets),
/// narrowed to the ones whose build id `ids` names when any does.
pub fn config_packing_owners(
    config: &crate::config::Config,
    ids: Option<&[String]>,
    packs_target: impl Fn(&str) -> bool,
) -> Vec<String> {
    let repository = config.repository_universe();
    let named = crates_named_by(&repository, ids);
    if !named.is_empty() {
        return named;
    }
    let defaults = config.effective_default_targets();
    let packing: Vec<&crate::config::CrateConfig> = repository
        .iter()
        .copied()
        .filter(|c| {
            crate::build_plan::crate_target_list(c, &defaults, |b| {
                crate::build_plan::build_is_skipped(b, |t| Ok(t.to_string()))
            })
            .iter()
            .any(|t| packs_target(t))
        })
        .collect();
    producing_crates(&packing, ids.filter(|ids| !ids.is_empty()), |_, build| {
        crate::build_plan::build_is_skipped(build, |t| Ok(t.to_string()))
    })
}

/// The crates of `repository` that `ids` names, in the order of `ids`.
fn crates_named_by(
    repository: &[&crate::config::CrateConfig],
    ids: Option<&[String]>,
) -> Vec<String> {
    let mut named: Vec<String> = Vec::new();
    for id in ids.into_iter().flatten() {
        if repository.iter().any(|c| &c.name == id) && !named.contains(id) {
            named.push(id.clone());
        }
    }
    named
}

/// The crates of `repository` with a build this run produces, narrowed to
/// the ones whose build id `ids` names when any does.
fn producing_crates(
    repository: &[&crate::config::CrateConfig],
    ids: Option<&[String]>,
    skipped: impl Fn(&crate::config::CrateConfig, &crate::config::BuildConfig) -> bool,
) -> Vec<String> {
    let entries: Vec<(String, Vec<String>)> = repository
        .iter()
        .map(|c| {
            let builds = crate::build_plan::crate_build_target_entries(c, &[], |b| skipped(c, b));
            let build_ids: Vec<String> = builds.iter().map(|b| b.id.raw().to_string()).collect();
            (c.name.clone(), build_ids)
        })
        .filter(|(_, build_ids)| !build_ids.is_empty())
        .collect();
    let by_id: Vec<String> = entries
        .iter()
        .filter(|(_, build_ids)| ids.is_some_and(|ids| build_ids.iter().any(|b| ids.contains(b))))
        .map(|(name, _)| name.clone())
        .collect();
    if by_id.is_empty() {
        entries.into_iter().map(|(name, _)| name).collect()
    } else {
        by_id
    }
}

/// The run's artifacts: inside a publish pass, every artifact the run
/// registered (the pass sets the other crates' aside), else the registry.
fn run_artifacts(ctx: &Context) -> &[crate::artifact::Artifact] {
    ctx.publish_pass
        .as_ref()
        .map_or(ctx.artifacts.all(), |p| p.run_artifacts.as_slice())
}

/// Whether this run, or the publish pass in progress, publishes a
/// repository-level entry (one MCP server, one Docker Hub description, one
/// schemastore PR, one npm or PyPI package, one homebrew-core formula)
/// owned by `owner`. Such an entry is one remote object whatever the crate,
/// so in a repository whose crates tag separately it is published once, in
/// its owner's pass, and its row carries the owner, which `tag rollback` of
/// the owner's tag unwinds and of another tag leaves alone. A run that does
/// not release the owner publishes none of it. A single crate and a
/// lockstep workspace publish it as before. An owner naming no crate of the
/// repository is read as the release owner, so the entry still has one pass.
pub fn publishes_owned_entry(ctx: &Context, owner: &str) -> bool {
    if !repository_tagged_separately(ctx) {
        return true;
    }
    let owner = owned_entry_crate(ctx, owner);
    ctx.config
        .selected_crates(&ctx.options.selected_crates)
        .iter()
        .any(|c| c.name == owner)
}

/// The crate a repository-level entry owned by `owner`
/// ([`packing_entry_owner`], or the entry's own owner) is published and gated under: `owner` when
/// it names a crate of the repository, else the release owner, as
/// [`publishes_owned_entry`] reads it.
pub fn owned_entry_crate<'a>(ctx: &'a Context, owner: &'a str) -> &'a str {
    if ctx
        .config
        .repository_universe()
        .iter()
        .any(|c| c.name == owner)
    {
        owner
    } else {
        ctx.config.release_owner_crate_name()
    }
}

/// The crates whose scopes a top-level entry's `skip:` and `if:` gates are
/// read under outside a publish pass, when the crates tag separately: every
/// selected crate when the entry sets no `ids:`, else the selected crates
/// among the ones the entry selects ([`packing_entry_owners`]: the crates
/// its `ids:` name, else the crates owning a run artifact its `ids:` match,
/// else the crates with a build this run produces). Empty when the gates
/// read the run's own scope (the crates share one version, or a publish
/// pass already scopes the run), and empty too when the entry's `ids:`
/// select no crate of the run: such an entry runs for none.
pub fn top_level_entry_crates(ctx: &Context, ids: Option<&[String]>) -> Vec<String> {
    if ctx.publish_pass.is_some() || !crates_tagged_separately(ctx) {
        return Vec::new();
    }
    let selected = ctx
        .config
        .selected_crates(&ctx.options.selected_crates)
        .into_iter()
        .map(|c| c.name.clone());
    match ids.filter(|ids| !ids.is_empty()) {
        None => selected.collect(),
        Some(ids) => {
            let owners = entry_selects_crates(ctx, ids);
            selected.filter(|c| owners.contains(c)).collect()
        }
    }
}

/// The crates of the repository a top-level entry's non-empty `ids:`
/// select, read as [`packing_entry_owners`] reads them over every artifact
/// kind.
pub fn entry_selects_crates(ctx: &Context, ids: &[String]) -> Vec<String> {
    packing_entry_owners(ctx, Some(ids), |_| true)
}

/// Whether `crate_name` is a separately tagged crate with no release tag
/// this run can read, in a run that is not a snapshot or nightly. Its
/// scope would fall back to the run's own variables, which carry a
/// sibling's version.
pub fn crate_tag_unresolved(ctx: &Context, crate_name: &str) -> bool {
    if !crates_tagged_separately(ctx) || ctx.is_snapshot() || ctx.is_nightly() {
        return false;
    }
    ctx.config
        .find_crate(crate_name)
        .is_some_and(|c| resolve_crate_tag(ctx, c).is_none())
}

/// The verbose line naming a repository-level entry another pass publishes.
pub fn owned_elsewhere_line(what: &str, owners: &[String]) -> String {
    let noun = if owners.len() == 1 { "crate" } else { "crates" };
    format!(
        "skipped {what} — owned by {noun} '{}', published in the owner's pass only",
        owners.join("', '")
    )
}

/// The line naming a repository-level entry whose owner this run does not
/// release (a `--workspace` or `--crate` selection that leaves it out).
pub fn owner_not_released_line(what: &str, owners: &[String]) -> String {
    let noun = if owners.len() == 1 { "crate" } else { "crates" };
    format!(
        "skipped {what} — owned by {noun} '{}', which this run does not release",
        owners.join("', '")
    )
}

/// Report a repository-level entry this pass does not publish: at verbose
/// when another pass of the run publishes it, at default when the run's
/// selection leaves every owner out, so the operator sees why it did not
/// publish.
pub fn report_owned_elsewhere(
    ctx: &Context,
    log: &crate::log::StageLogger,
    what: &str,
    owners: &[String],
) {
    let released = ctx.config.selected_crates(run_selection(ctx));
    let owners: Vec<String> = owners
        .iter()
        .map(|o| owned_entry_crate(ctx, o).to_string())
        .collect();
    if owners.iter().any(|o| released.iter().any(|c| &c.name == o)) {
        log.verbose(&owned_elsewhere_line(what, &owners));
    } else {
        log.status(&owner_not_released_line(what, &owners));
    }
}
