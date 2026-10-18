//! A workspace's `skip:` list applied to the crates the workspace declares,
//! in a run that applies no workspace overlay (`--workspace`, or a `--crate`
//! selection inside one workspace), where the run's `--skip` holds only the
//! entries every workspace lists.

use super::{crates_tagged_separately, publish_pass_candidates};
use crate::context::Context;
use crate::publisher_kind::PublisherKind;

/// The entries a workspace's `skip:` list added to the run's `--skip` set
/// while the publishing stages act for one crate
/// ([`super::for_each_publish_pass`]).
#[derive(Debug, Clone)]
pub struct WorkspaceSkip {
    /// The crate whose workspace's list is applied.
    pub crate_name: String,
    /// The entries the list added; one the run's `--skip` already held is
    /// the run's own and is left out.
    pub tokens: Vec<String>,
}

/// Run `body` with `crate_name`'s workspace `skip:` list in the run's
/// `--skip` set, as `--workspace` would put it there for the whole run, and
/// recorded on [`Context::workspace_skip`] so a skip line names the
/// workspace. The run's `--skip` set is restored afterwards.
pub(super) fn with_workspace_skip<T>(
    ctx: &mut Context,
    crate_name: &str,
    body: impl FnOnce(&mut Context) -> T,
) -> T {
    let mut tokens: Vec<String> = Vec::new();
    for token in ctx.config.workspace_skip_for(crate_name) {
        if !ctx.options.skip_stages.contains(token) && !tokens.contains(token) {
            tokens.push(token.clone());
        }
    }
    let run_skip = ctx.options.skip_stages.clone();
    ctx.options.skip_stages.extend(tokens.iter().cloned());
    let outer = ctx.workspace_skip.replace(WorkspaceSkip {
        crate_name: crate_name.to_string(),
        tokens,
    });
    let result = body(ctx);
    ctx.options.skip_stages = run_skip;
    ctx.workspace_skip = outer;
    result
}

/// The one crate a run whose crates tag separately releases, when it
/// releases exactly one: the selected crate holding its own release tag.
/// The normal per-crate monorepo release has this shape (a push tags one
/// crate and the run has no `--crate`), and with a single crate there is no
/// publish pass, so this is the crate whose workspace's `skip:` the
/// publishing stages read. `None` inside a pass, when the crates share one
/// version, and when the run releases no crate or several.
pub fn sole_released_crate(ctx: &Context) -> Option<String> {
    if ctx.publish_pass.is_some() || !crates_tagged_separately(ctx) {
        return None;
    }
    let mut released = publish_pass_candidates(ctx)
        .into_iter()
        .map(|(name, _)| name);
    let only = released.next()?;
    released.next().is_none().then_some(only)
}

/// Whether the publisher `token` names publishes one object per crate
/// ([`PublisherKind::publishes_each_crate`]), so a workspace's `skip:`
/// entry for it is applied crate by crate whatever the tag mode.
pub fn publishes_each_crate(token: &str) -> bool {
    PublisherKind::all().any(|k| k.token() == token && k.publishes_each_crate())
}

/// What [`narrow_selection_for`] did to the run's crate selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceNarrowing {
    /// No selected crate's workspace lists the publisher.
    Unchanged,
    /// The selection now leaves out the crates whose workspace lists the
    /// publisher, one reason per crate left out.
    Narrowed(Vec<String>),
    /// Every selected crate's workspace lists the publisher, one reason per
    /// crate; the selection is unchanged and the publisher does not run.
    AllSkipped(Vec<String>),
}

/// Leave out of the run's crate selection every crate whose workspace's
/// `skip:` lists the publisher `token`, for a publisher whose work is one
/// object per crate ([`PublisherKind::publishes_each_crate`]). A run whose
/// crates share one tag runs such a publisher once over all of them, so the
/// workspace's own opt-out is applied crate by crate here. The caller
/// restores the selection after the publisher ran.
///
/// A publisher that runs once for the repository is left `Unchanged`: the
/// run-wide entries every workspace lists are already in `--skip`, and the
/// rest are named by the warning the release prints at setup.
pub fn narrow_selection_for(ctx: &mut Context, token: &str) -> WorkspaceNarrowing {
    if !publishes_each_crate(token) {
        return WorkspaceNarrowing::Unchanged;
    }
    let selected: Vec<String> = ctx
        .config
        .selected_crates(&ctx.options.selected_crates)
        .into_iter()
        .map(|c| c.name.clone())
        .collect();
    let (skipped, kept): (Vec<String>, Vec<String>) = selected
        .into_iter()
        .partition(|c| ctx.workspace_skip_reason(c, token).is_some());
    let reasons: Vec<String> = skipped
        .iter()
        .filter_map(|c| ctx.workspace_skip_reason(c, token))
        .collect();
    if reasons.is_empty() {
        WorkspaceNarrowing::Unchanged
    } else if kept.is_empty() {
        WorkspaceNarrowing::AllSkipped(reasons)
    } else {
        ctx.options.selected_crates = kept;
        WorkspaceNarrowing::Narrowed(reasons)
    }
}
