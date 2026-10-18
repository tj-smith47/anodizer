//! Which crate owns a repository-level publisher entry, and the lines a run
//! prints for an entry owned by a crate it does not release.

use super::*;

/// What a repository-level entry packs, read from a crate's config before
/// its builds run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackedOutput {
    /// Archives: a build this run produces, and an archive entry whose
    /// formats (or a `format_overrides` row) hold a format other than
    /// `binary` or `none` (an `npms:` entry).
    Archives,
    /// Binaries: a build this run produces (a `pypis:` or `homebrew_cores:`
    /// entry).
    Binaries,
    /// macOS downloads: a build this run produces for an `apple-darwin`
    /// target (a top-level `homebrew_casks:` entry, an `iru:` block).
    MacosDownloads,
    /// Any artifact: a build this run produces (the crates an entry's `ids:`
    /// select for its gates).
    Anything,
}

/// What one kind of repository-level entry packs: the run artifacts it
/// takes, and the same set read from the config before the builds ran.
/// Each publisher declares one, and every reader of the entry's owner (the
/// publisher, `check config`, the release's early check, `tag rollback`)
/// passes it, so all of them read one rule.
#[derive(Debug, Clone, Copy)]
pub struct EntryPacks {
    /// Whether a run artifact is one the entry packs.
    pub artifact: fn(&crate::artifact::Artifact) -> bool,
    /// The same set, read from a crate's config.
    pub output: PackedOutput,
}

impl EntryPacks {
    /// An entry over every artifact kind ([`PackedOutput::Anything`]).
    pub const ANYTHING: EntryPacks = EntryPacks {
        artifact: |_| true,
        output: PackedOutput::Anything,
    };
}

/// The order [`packing_entry_owner`] reads, as the resilience page states
/// it (`advanced/release-resilience.md`, between its `packing-owner-order`
/// markers); a test holds the page's list to these lines.
pub const PACKING_OWNER_ORDER: [&str; 6] = [
    "The candidates are the crates the entry's `ids` names, in the order of `ids`, else every crate of the repository, with `ids` matched against build ids.",
    "Of those, the first that built an artifact the entry packs in this run.",
    "Else, the first this run releases whose config builds such an artifact: a build that is not skipped and builds a target this run's target selection keeps (`--targets`, `--host-targets`, `--single-target`, a `--split` shard), an `apple-darwin` target for a cask or an Iru item, and for npm an archive in a format other than `binary`. A plan made before the builds run (preflight, a reconcile) reads this step, so it names the owner the publish names.",
    "Else, the first whose config builds such an artifact, whether this run releases it or not.",
    "Else, the first crate the entry's `ids` names, when it names one.",
    "Else, the release owner.",
];

/// The crate a repository-level entry that packs the run's artifacts (one
/// npm package, one PyPI project, one homebrew-core formula, one top-level
/// cask, one Iru library item) belongs to: the first of
/// [`packing_entry_owners`], else the release owner.
pub fn packing_entry_owner(ctx: &Context, ids: Option<&[String]>, packs: &EntryPacks) -> String {
    packing_entry_owners(ctx, ids, packs)
        .into_iter()
        .next()
        .unwrap_or_else(|| ctx.config.release_owner_crate_name().to_string())
}

/// Every crate whose artifacts an entry packs, in order. The candidates are
/// the crates of the repository `ids` names, in the order of `ids`, else
/// every crate of the repository, in repository order. Of those:
///
/// - the ones owning a run artifact the entry packs and `ids` matches
///   ([`crate::artifact::matches_id_filter`]; inside a publish pass the
///   run's artifacts are the ones the pass set aside as well as its own);
/// - else the ones this run releases ([`run_selection`]) whose config packs
///   such an artifact, under the run's build `skip:` values and its target
///   selection ([`Context::run_kept_targets`]): the artifacts
///   the run plans, so a reader before the builds ran (preflight's plan, a
///   reconcile) picks the owner the publish pass picks once they exist;
/// - else the ones whose config packs such an artifact, released or not
///   ([`config_packing_owners`]);
/// - else the crates `ids` names.
///
/// Empty when `ids` names no crate and no candidate packs anything. A crate
/// `ids` names that packs nothing (a library listed before the binary
/// crate) is passed over when another named crate packs, so it never owns a
/// package of another crate's archives.
pub fn packing_entry_owners(
    ctx: &Context,
    ids: Option<&[String]>,
    packs: &EntryPacks,
) -> Vec<String> {
    let repository = ctx.config.repository_universe();
    let candidates = OwnerCandidates::of(&repository, ids);
    if packs.output == PackedOutput::Anything && candidates.named {
        return candidates.names();
    }
    let artifacts = run_artifacts(ctx);
    let packed: Vec<String> = candidates
        .crates
        .iter()
        .filter(|c| {
            artifacts.iter().any(|a| {
                a.crate_name == c.name
                    && (packs.artifact)(a)
                    && (candidates.named
                        || crate::artifact::matches_id_filter(a, candidates.build_ids))
            })
        })
        .map(|c| c.name.clone())
        .collect();
    if !packed.is_empty() {
        return packed;
    }
    let skipped = |krate: &crate::config::CrateConfig, build: &crate::config::BuildConfig| {
        crate::build_plan::skipped_in(ctx, krate)(build)
    };
    let released = ctx.config.selected_crates(run_selection(ctx));
    let defaults = ctx.config.effective_default_targets();
    let kept = |targets: &[String]| ctx.run_kept_targets(targets);
    // A build whose targets the run's selection drops produces nothing in
    // this run, so the plan must pass it over as the publish does; without a
    // selection an explicit `targets: []` keeps counting as it always has.
    let planned_skip = |krate: &crate::config::CrateConfig, build: &crate::config::BuildConfig| {
        skipped(krate, build)
            || (ctx.is_target_restricted_build()
                && kept(build.targets.as_deref().unwrap_or(&defaults)).is_empty())
    };
    let planned = candidates
        .narrowed_to(|c| released.iter().any(|r| r.name == c.name))
        .config_owners(&ctx.config, packs.output, planned_skip, kept);
    if !planned.is_empty() {
        return planned;
    }
    candidates
        .or_named(candidates.config_owners(&ctx.config, packs.output, skipped, |t| t.to_vec()))
}

/// [`packing_entry_owners`] from the config alone, for a reader with no run
/// artifacts (`check config`, the release's early owner check, `tag
/// rollback` reading a tag no run record covers): the candidates whose
/// config packs what the entry packs, with a build `skip:` read literally.
///
/// This is the set of crates a run could make the owner, so a reader of a
/// published state probes every one of them; the owner one run chose is
/// the one its run record names
/// ([`crate::publish_report::PublisherResult::entry_owners`]).
pub fn config_packing_owners(
    config: &crate::config::Config,
    ids: Option<&[String]>,
    packs: &EntryPacks,
) -> Vec<String> {
    let repository = config.repository_universe();
    let candidates = OwnerCandidates::of(&repository, ids);
    candidates.or_named(config_packers(&candidates, config, packs))
}

/// The candidates whose config packs what the entry packs, with no fallback
/// to the crates `ids` names.
fn config_packers(
    candidates: &OwnerCandidates<'_, '_>,
    config: &crate::config::Config,
    packs: &EntryPacks,
) -> Vec<String> {
    if packs.output == PackedOutput::Anything && candidates.named {
        return candidates.names();
    }
    candidates.config_owners(
        config,
        packs.output,
        |_, build| crate::build_plan::build_is_skipped(build, |t| Ok(t.to_string())),
        |t| t.to_vec(),
    )
}

/// [`config_packing_owners`], else the release owner (the owner a run
/// falls back to when no crate packs the entry): every crate a release run
/// could make the entry's owner.
pub fn config_packing_candidates(
    config: &crate::config::Config,
    ids: Option<&[String]>,
    packs: &EntryPacks,
) -> Vec<String> {
    let owners = config_packing_owners(config, ids, packs);
    if owners.is_empty() {
        vec![config.release_owner_crate_name().to_string()]
    } else {
        owners
    }
}

/// The refusal for an entry no run can own: in a repository whose crates
/// tag separately, no candidate crate's config packs what the entry packs,
/// so no pass publishes it. `None` when some crate packs it, or when the
/// crates share one version (the entry then runs in the one pass).
pub fn unownable_entry_error(
    config: &crate::config::Config,
    label: &str,
    ids: Option<&[String]>,
    packs: &EntryPacks,
) -> Option<String> {
    let repository = config.repository_universe();
    if !config.crates_tag_separately()
        || !config_packers(&OwnerCandidates::of(&repository, ids), config, packs).is_empty()
    {
        return None;
    }
    let what = match packs.output {
        PackedOutput::Archives => "archives",
        PackedOutput::Binaries => "binaries",
        PackedOutput::MacosDownloads => "macOS downloads",
        PackedOutput::Anything => "artifacts",
    };
    let whose = match ids.filter(|ids| !ids.is_empty()) {
        Some(ids) => format!("of its ids: ({})", ids.join(", ")),
        None => "of the repository".to_string(),
    };
    Some(format!(
        "{label} packs no crate's {what}: no crate {whose} has a build that produces them, so no pass of a release publishes it; set its ids: to the crate whose {what} it packs"
    ))
}

/// The crates an entry could be owned by: the crates of the repository its
/// `ids` name, in the order of `ids`, else every crate of the repository,
/// with `ids` then read as build ids.
struct OwnerCandidates<'a, 'i> {
    crates: Vec<&'a crate::config::CrateConfig>,
    named: bool,
    build_ids: Option<&'i [String]>,
}

impl<'a, 'i> OwnerCandidates<'a, 'i> {
    fn of(repository: &[&'a crate::config::CrateConfig], ids: Option<&'i [String]>) -> Self {
        let mut crates: Vec<&crate::config::CrateConfig> = Vec::new();
        for id in ids.into_iter().flatten() {
            if let Some(c) = repository.iter().copied().find(|c| &c.name == id)
                && !crates.iter().any(|k| k.name == c.name)
            {
                crates.push(c);
            }
        }
        if crates.is_empty() {
            OwnerCandidates {
                crates: repository.to_vec(),
                named: false,
                build_ids: ids.filter(|ids| !ids.is_empty()),
            }
        } else {
            OwnerCandidates {
                crates,
                named: true,
                build_ids: None,
            }
        }
    }

    /// The same candidates, keeping only the crates `keep` admits.
    fn narrowed_to(&self, keep: impl Fn(&crate::config::CrateConfig) -> bool) -> Self {
        OwnerCandidates {
            crates: self.crates.iter().copied().filter(|c| keep(c)).collect(),
            named: self.named,
            build_ids: self.build_ids,
        }
    }

    fn names(&self) -> Vec<String> {
        self.crates.iter().map(|c| c.name.clone()).collect()
    }

    /// `owners`, else the crates `ids` names when it names any: a crate the
    /// entry names whose config shows no build (a build the config cannot
    /// read before the run) is still the one it asked for.
    fn or_named(&self, owners: Vec<String>) -> Vec<String> {
        if owners.is_empty() && self.named {
            self.names()
        } else {
            owners
        }
    }

    /// The candidates whose config packs `output`, narrowed to the ones
    /// whose build id the entry's `ids` names when any does. `kept` is the
    /// run's target selection over a crate's targets.
    fn config_owners(
        &self,
        config: &crate::config::Config,
        output: PackedOutput,
        skipped: impl Fn(&crate::config::CrateConfig, &crate::config::BuildConfig) -> bool,
        kept: impl Fn(&[String]) -> Vec<String>,
    ) -> Vec<String> {
        let defaults = config.effective_default_targets();
        let packing: Vec<&crate::config::CrateConfig> = self
            .crates
            .iter()
            .copied()
            .filter(|c| crate_config_packs(c, &defaults, output, |b| skipped(c, b), &kept))
            .collect();
        producing_crates(&packing, self.build_ids, skipped)
    }
}

/// Whether a crate's config produces what an entry packs: a build this run
/// produces, for an `apple-darwin` target the run's selection (`kept`)
/// keeps when the entry takes macOS downloads, and an archive in a format other than `binary` or `none`
/// when it takes archives.
fn crate_config_packs(
    krate: &crate::config::CrateConfig,
    default_targets: &[String],
    output: PackedOutput,
    skipped: impl Fn(&crate::config::BuildConfig) -> bool,
    kept: impl Fn(&[String]) -> Vec<String>,
) -> bool {
    let targets = kept(&crate::build_plan::crate_target_list(
        krate,
        default_targets,
        &skipped,
    ));
    let builds = !crate::build_plan::crate_build_target_entries(krate, &[], &skipped).is_empty();
    match output {
        PackedOutput::Anything | PackedOutput::Binaries => builds,
        PackedOutput::MacosDownloads => targets.iter().any(|t| t.contains("apple-darwin")),
        PackedOutput::Archives => builds && produces_archives(krate),
    }
}

/// Whether one of a crate's archive entries writes an archive file: a
/// format, or a `format_overrides` format, other than `binary` (the bare
/// executable) or `none`. An entry with no `formats:` writes `tar.gz`.
fn produces_archives(krate: &crate::config::CrateConfig) -> bool {
    let archive = |f: &String| f != "binary" && f != "none";
    crate::archive_selection::effective_archive_configs(krate)
        .iter()
        .any(|a| {
            a.formats.as_ref().is_none_or(|f| f.iter().any(archive))
                || a.format_overrides
                    .iter()
                    .flatten()
                    .any(|o| o.formats.iter().flatten().any(archive))
        })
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
/// among the ones the entry's `ids:` select ([`entry_selects_crates`]: the
/// crates its `ids:` name, else the crates owning a run artifact whose
/// build id it names, else the crates whose config has a build of that id
/// this run does not skip). Empty when the gates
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
    packing_entry_owners(ctx, Some(ids), &EntryPacks::ANYTHING)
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
