//! Whether this run releases a crate: the one reader of a crate's release
//! skip, and the crate a root hook reports.

use super::{crates_tagged_separately, publish_pass_candidates};
use crate::context::Context;

/// Why this run does not release `crate_name`, or `None` when it does: the
/// one reader of a crate's release skip, which the release stage, the
/// release URLs derived before it, the root hooks, the prepublish guard and
/// the repository-level artifacts all ask. In order:
///
/// - the run's `--skip` or `--publishers` leaves `github-release` out
///   (`--skip=release` implies it);
/// - the crate's workspace lists `release` or `github-release` in its
///   `skip:`;
/// - the crate's `release.skip` (the release block's one gate) renders true
///   in the crate's own scope ([`crate::entry_gate::entry_gate`], which reads
///   a crate with no tag the way every other entry gate does);
/// - a nightly run sets `nightly.publish_release: false`;
/// - a nightly run sets `nightly.skip_if_no_changes` and the changelog range
///   since the crate's previous tag holds no notable entry (read once the
///   changelog stage ran; an absent range is no reason to skip).
///
/// The reason is the line the release stage prints. `Ok(None)` for a crate
/// with no `release:` block. An `Err` is a `release.skip` that does not
/// render, which the stage reports; a step that runs before the stage reads
/// it as no skip.
pub fn release_skipped_by_config(
    ctx: &Context,
    crate_name: &str,
) -> anyhow::Result<Option<String>> {
    if ctx.publisher_deselected("github-release") {
        return Ok(Some(ctx.deselected_reason("github-release")));
    }
    release_turned_off_by_config(ctx, crate_name)
}

/// [`release_skipped_by_config`] without the run's own `--skip` and
/// `--publishers`: why no run of this release, on any leg, publishes
/// `crate_name`'s GitHub release, or `None` when some leg would. A
/// workspace's `skip:` counts here whether the run reads it crate by crate
/// or a `--workspace` overlay put it in the run's `--skip` set
/// ([`crate::config::Config::repository_workspace_of`]).
///
/// # Errors
///
/// As [`release_skipped_by_config`].
pub fn release_turned_off_by_config(
    ctx: &Context,
    crate_name: &str,
) -> anyhow::Result<Option<String>> {
    if let Some(ws) = ctx.config.repository_workspace_of(crate_name)
        && let Some((stage, listed)) = ["release", "github-release"].iter().find_map(|stage| {
            ws.skip
                .iter()
                .find(|s| crate::context::skip_entry_covers(s, stage))
                .map(|listed| (stage, listed))
        })
    {
        return Ok(Some(format!(
            "skipped {stage} for crate '{crate_name}' — workspace '{}' skips {listed}",
            ws.name
        )));
    }
    let Some(release) = ctx
        .config
        .find_crate(crate_name)
        .and_then(|c| c.release.as_ref())
    else {
        return Ok(None);
    };
    if release_gate_skips(ctx, crate_name, release)? {
        return Ok(Some(format!("release skipped for crate '{crate_name}'")));
    }
    let nightly = ctx.config.nightly.as_ref().filter(|_| ctx.is_nightly());
    if nightly.and_then(|n| n.publish_release) == Some(false) {
        return Ok(Some(format!(
            "release skipped for crate '{crate_name}' (nightly.publish_release: false)"
        )));
    }
    if nightly.and_then(|n| n.skip_if_no_changes) == Some(true)
        && let Some(range) = ctx
            .stage_outputs
            .release_body_range
            .as_ref()
            .or_else(|| ctx.stage_outputs.changelog_ranges.get(crate_name))
        && range.notable_entries == 0
        // A family with no previous tag has never released, so every commit
        // in its history is a change: the first nightly always cuts.
        && let Some(previous_tag) = range.previous_tag.as_deref()
    {
        return Ok(Some(format!(
            "skipping nightly release for crate '{crate_name}': no notable changes since {previous_tag}"
        )));
    }
    Ok(None)
}

/// Whether `release`, the release block of `crate_name`, turns itself off:
/// its `skip` renders true in the crate's own scope
/// ([`crate::entry_gate::entry_gate`], which reads a crate with no tag the
/// way every other entry gate does). [`release_skipped_by_config`] asks it
/// beside the run's own skips; the download URL seed asks it alone, since a
/// real release of the crate would seed its URLs whatever this run skips.
///
/// A crate tagged on its own cadence with no release tag has no version to
/// read the gate under: a dry run reads a version-reading `skip` as active
/// with one warning, as every other entry gate does, and a real run refuses
/// it here, naming the crate and the key, before any release is made.
///
/// # Errors
///
/// The `skip` template does not render, the crate's tag is not a version,
/// or a real run reads a version-reading `skip` on a crate with no tag.
pub fn release_gate_skips(
    ctx: &Context,
    crate_name: &str,
    release: &crate::config::ReleaseConfig,
) -> anyhow::Result<bool> {
    use anyhow::Context as _;
    if !ctx.is_dry_run()
        && release
            .skip
            .as_ref()
            .is_some_and(crate::entry_gate::gate_reads_version)
        && super::crate_tag_unresolved(ctx, crate_name)
    {
        anyhow::bail!(
            "release: cannot evaluate release.skip for crate '{crate_name}': it reads the version or tag, and crate '{crate_name}' has no release tag in this run; tag the crate, or write a release.skip that reads neither"
        );
    }
    let gate = crate::entry_gate::entry_gate(
        ctx,
        Some(crate_name),
        release.skip.as_ref(),
        None,
        None,
        None,
    )
    .with_context(|| format!("release: render skip template for crate '{crate_name}'"))?;
    Ok(!gate.is_active())
}

/// Whether a step that runs before the release stage reads `crate_name`'s
/// release as skipped ([`release_skipped_by_config`]); a `release.skip` that
/// does not render is the stage's error to report, not a skip.
pub fn release_skip_configured(ctx: &Context, crate_name: &str) -> bool {
    matches!(release_skipped_by_config(ctx, crate_name), Ok(Some(_)))
}

/// The crates among the run's selection, narrowed to `only` when given,
/// that have a resolved `release:` block (their own, with the top-level
/// block folded in at load): the one answer to "does this run carry a
/// configured GitHub release".
pub fn configured_release_crates<'a>(
    ctx: &'a Context,
    only: Option<&[String]>,
) -> Vec<&'a crate::config::CrateConfig> {
    ctx.config
        .selected_crates(&ctx.options.selected_crates)
        .into_iter()
        .filter(|c| only.is_none_or(|names| names.iter().any(|n| n == &c.name)))
        .filter(|c| c.release.is_some())
        .collect()
}

/// Why a release run fires none of its after lanes, as
/// [`after_lanes_held`] decides it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterLanesHeld {
    /// A `--prepare` run publishes nothing.
    Prepare,
    /// A run limited by `--publishers`, with no GitHub release it would
    /// publish: the run without the list fires them.
    PublishersLeg,
    /// The run leaves out github-release while a crate it carries has a
    /// GitHub release some run publishes; that run fires them.
    AnotherRunPublishesTheRelease,
}

impl AfterLanesHeld {
    /// The line the run prints in place of its after lanes.
    pub fn line(self) -> &'static str {
        match self {
            AfterLanesHeld::Prepare => AFTER_LANES_HELD_PREPARE,
            AfterLanesHeld::PublishersLeg => AFTER_LANES_HELD_PUBLISHERS,
            AfterLanesHeld::AnotherRunPublishesTheRelease => AFTER_LANES_HELD_RELEASE,
        }
    }
}

/// The skip line of a `--prepare` run.
pub const AFTER_LANES_HELD_PREPARE: &str =
    "skipped after hooks — a --prepare run publishes nothing, so it fires none";
/// The skip line of a `--publishers` run that publishes no GitHub release.
pub const AFTER_LANES_HELD_PUBLISHERS: &str =
    "skipped after hooks — a run limited by --publishers fires none";
/// The skip line of a run that leaves a configured GitHub release out.
pub const AFTER_LANES_HELD_RELEASE: &str =
    "skipped after hooks — this run does not run github-release; the run that does fires them";

/// Whether a release run holds its after lanes back, and why, so a release
/// split across runs fires them once:
///
/// - a `--prepare` run fires none;
/// - when some crate the run carries (narrowed to `only`) has a GitHub
///   release its config does not turn off ([`configured_release_crates`],
///   [`release_turned_off_by_config`]), the run that publishes it fires
///   them, and a run that leaves github-release out holds them;
/// - otherwise a run limited by `--publishers` holds them, and any other
///   run fires them at its end.
///
/// A crate whose `release.skip` does not render counts as released, since
/// the run that reaches the release stage reports it.
pub fn after_lanes_held(ctx: &Context, only: Option<&[String]>) -> Option<AfterLanesHeld> {
    if ctx.options.prepare {
        return Some(AfterLanesHeld::Prepare);
    }
    let release_published = configured_release_crates(ctx, only)
        .into_iter()
        .any(|c| !matches!(release_turned_off_by_config(ctx, &c.name), Ok(Some(_))));
    if release_published {
        return ctx
            .publisher_deselected("github-release")
            .then_some(AfterLanesHeld::AnotherRunPublishesTheRelease);
    }
    (!ctx.options.publisher_allowlist.is_empty()).then_some(AfterLanesHeld::PublishersLeg)
}

/// The skip line of a run that fires the after lanes of the crates it
/// carries and leaves the root lane to the run that carries `owner`, the
/// crate that owns the shared tag ([`root_after_lane_held`]).
pub fn root_after_lane_held_line(owner: &str) -> String {
    format!("skipped root after hooks — the run that carries crate '{owner}' fires them")
}

/// The crate whose run fires the root `after:` lane, when this run leaves
/// it to that run; `None` when this run fires it.
///
/// The root lane fires once per tag. Only a release the operator split by
/// crate on purpose (`ContextOptions::split_selection`: `--crate`,
/// `--workspace`, or a publish run of a dist such a run wrote) can carry
/// part of a shared tag. For each tag family among the crates this run
/// carries (the selection, narrowed to `only`) that more than one crate
/// shares, the owner is the first crate of the repository with a GitHub
/// release its config keeps, else the release owner
/// ([`crate::config::Config::release_owner_crate_name`]) when it shares
/// the tag, else the first crate under the tag. The run carries the owner
/// when it selected it, or the owner's GitHub release reaches this run; a
/// run that does not carry the owner holds the root lane. Crates on tags of
/// their own each fire it on their own run.
pub fn root_after_lane_held(ctx: &Context, only: Option<&[String]>) -> Option<String> {
    if !ctx.options.split_selection {
        return None;
    }
    let selected = ctx.config.selected_crates(&ctx.options.selected_crates);
    let carried: Vec<&crate::config::CrateConfig> = selected
        .iter()
        .copied()
        .filter(|c| only.is_none_or(|names| names.iter().any(|n| n == &c.name)))
        .collect();
    let keeps_release = |c: &crate::config::CrateConfig| {
        c.release.is_some() && !matches!(release_turned_off_by_config(ctx, &c.name), Ok(Some(_)))
    };
    let universe = ctx.config.repository_universe();
    let release_owner = ctx.config.release_owner_crate_name();
    let mut families: Vec<String> = Vec::new();
    for family in carried.iter().map(|c| c.tag_family_template()) {
        if !families.contains(&family) {
            families.push(family);
        }
    }
    for family in families {
        let members: Vec<&crate::config::CrateConfig> = universe
            .iter()
            .copied()
            .filter(|c| c.tag_family_template() == family)
            .collect();
        if members.len() < 2 {
            continue;
        }
        let Some(owner) = members
            .iter()
            .find(|c| keeps_release(c))
            .or_else(|| members.iter().find(|c| c.name == release_owner))
            .or_else(|| members.first())
        else {
            continue;
        };
        let carries_owner = carried.iter().any(|c| c.name == owner.name)
            || (selected.iter().any(|c| c.name == owner.name)
                && keeps_release(owner)
                && !ctx.publisher_deselected("github-release"));
        if !carries_owner {
            return Some(owner.name.clone());
        }
    }
    None
}

/// Whether this run releases `crate_name`, the one answer every step after
/// the tag asks (the announce render check and stage, the root hooks, the
/// release targets): the crate is not in the release
/// stage's record of the crates it skipped, and, while that stage has not
/// run, its config does not skip it ([`release_skip_configured`], which
/// reads the run-wide `--skip=release` / `--skip=github-release` too). Once
/// the stage ran, its record is the answer.
pub fn released_in_this_run(ctx: &Context, crate_name: &str) -> bool {
    !ctx.stage_outputs
        .release_skipped_crates
        .iter()
        .any(|c| c == crate_name)
        && (ctx.stage_outputs.release_stage_ran || !release_skip_configured(ctx, crate_name))
}

/// The crate a root hook reports when the crates tag separately: among the
/// selected crates holding their own release tag whose release this run
/// does not skip ([`release_skipped_by_config`], read before the release
/// stage runs as well as after it),
/// the release owner ([`crate::config::Config::release_owner_crate_name`])
/// when it is one of them, else the first of them with a `release:` block
/// in repository order, else the first of them. `None` when the crates
/// share one version, or the run releases none of them: the hook then reads
/// the run's own variables.
pub fn root_hook_crate(ctx: &Context) -> Option<String> {
    if !crates_tagged_separately(ctx) {
        return None;
    }
    let released: Vec<String> = publish_pass_candidates(ctx)
        .into_iter()
        .map(|(name, _)| name)
        .filter(|c| released_in_this_run(ctx, c))
        .collect();
    let owner = ctx.config.release_owner_crate_name();
    if released.iter().any(|c| c == owner) {
        return Some(owner.to_string());
    }
    ctx.config
        .repository_universe()
        .iter()
        .filter(|c| c.release.is_some())
        .map(|c| c.name.clone())
        .find(|c| released.contains(c))
        .or_else(|| released.into_iter().next())
}
