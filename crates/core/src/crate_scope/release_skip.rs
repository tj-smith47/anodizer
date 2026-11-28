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

/// Whether this run leaves the GitHub release of a crate it carries to
/// another leg of the same release: the run's own selection deselects
/// github-release (`--prepare`, `--skip=release`, `--skip=github-release`,
/// a `--publishers` list without it), and some crate among the selected
/// crates, narrowed to `only` when given, has a `release:` block that its
/// config does not turn off ([`release_turned_off_by_config`]). A crate
/// whose `release.skip` does not render counts as released, since the leg
/// that runs the release stage is the one that reports it.
///
/// `false` when no crate the run carries would publish a GitHub release on
/// any leg: there is then no other leg to wait for.
pub fn another_leg_publishes_the_release(ctx: &Context, only: Option<&[String]>) -> bool {
    ctx.publisher_deselected("github-release")
        && ctx
            .config
            .selected_crates(&ctx.options.selected_crates)
            .into_iter()
            .filter(|c| only.is_none_or(|names| names.iter().any(|n| n == &c.name)))
            .any(|c| {
                c.release.is_some()
                    && !matches!(release_turned_off_by_config(ctx, &c.name), Ok(Some(_)))
            })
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
