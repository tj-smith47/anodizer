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

/// Whether a workspace's `skip:` entry for `name` leaves that workspace's
/// crates out whatever the tag mode: `release`, `github-release` and a
/// publisher that publishes each crate on its own. Every other entry leaves
/// them out only when the crates tag separately; a run whose crates share one
/// tag runs it once for all of them.
pub fn workspace_skip_applies_in_every_mode(name: &str) -> bool {
    ["release", "github-release"].contains(&name) || publishes_each_crate(name)
}

/// Why `name` (a stage, a publisher, or a name a skip entry implies such as
/// [`crate::context::CUSTOM_PUBLISHERS`]) leaves out `crate_name` because
/// the workspace declaring the crate lists it, or an entry implying it, in
/// its `skip:`; `None` when it does not. The one reader of a workspace's
/// list for a step that runs outside the publish passes, so the custom
/// publishers, the milestone close and preflight leave out the crates the
/// passes leave out.
pub fn workspace_leaves_out(ctx: &Context, crate_name: &str, name: &str) -> Option<String> {
    if !workspace_skip_applies_in_every_mode(name) && !crates_tagged_separately(ctx) {
        return None;
    }
    ctx.workspace_skip_reason(crate_name, name)
}

/// Why `name` leaves out an artifact registered under `crate_name`: the
/// crate's workspace lists it ([`workspace_leaves_out`]). An artifact owned by
/// no crate of the repository (a project-level `extra_files` entry,
/// `metadata.json`) is the release owner's ([`super::owned_entry_crate`]), so
/// it is left out with the owner's crate. Every artifact is left out when
/// `name` leaves out every crate this run releases, which is what
/// `--skip=publish` does for the whole run; the reason is then the first such
/// crate's, the line its own artifacts print.
pub fn artifact_left_out(ctx: &Context, crate_name: &str, name: &str) -> Option<String> {
    if let Some(reason) = workspace_leaves_out(ctx, super::owned_entry_crate(ctx, crate_name), name)
    {
        return Some(reason);
    }
    let released: Vec<String> = publish_pass_candidates(ctx)
        .into_iter()
        .map(|(c, _)| c)
        .collect();
    if released.is_empty() {
        return None;
    }
    let reasons: Vec<String> = released
        .iter()
        .filter_map(|c| workspace_leaves_out(ctx, c, name))
        .collect();
    (reasons.len() == released.len())
        .then(|| reasons.into_iter().next())
        .flatten()
}

/// Why the publisher `token` leaves out a repository-level entry owned by
/// `owner` (a top-level cask, the top-level `aur_sources`): the workspace of
/// the crate the entry is published under ([`super::owned_entry_crate`])
/// lists the publisher. A run whose crates share one tag runs the publisher
/// once, so the entry is held to its own crate's workspace here, as a
/// separately tagged run holds it in that crate's pass.
pub fn owned_entry_left_out(ctx: &Context, owner: &str, token: &str) -> Option<String> {
    workspace_leaves_out(ctx, super::owned_entry_crate(ctx, owner), token)
}

/// Print `reason`, a workspace skip line of the running publisher, unless
/// it already printed, and hold it on [`Context::workspace_left_out`]: the
/// narrowing names a crate its selection leaves out and the publisher's
/// top-level path names an entry left out with that same crate, which is
/// one line. A publisher that then publishes nothing records
/// `skipped-workspace`.
pub fn report_left_out(ctx: &mut Context, log: &crate::log::StageLogger, reason: String) {
    if !ctx.workspace_left_out.contains(&reason) {
        log.status(&reason);
        ctx.workspace_left_out.push(reason);
    }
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
    narrow_selection_by(ctx, |ctx, c| workspace_leaves_out(ctx, c, token))
}

/// Why a run with no publish passes (preflight) leaves `crate_name` out of
/// the publisher `name`: the crate's workspace lists the publisher, or lists
/// `publish` while the crates tag separately, which is what the crate's
/// publish pass skips ([`super::for_each_publish_pass`]).
pub fn publisher_leaves_out(ctx: &Context, crate_name: &str, name: &str) -> Option<String> {
    workspace_leaves_out(ctx, crate_name, name)
        .or_else(|| workspace_leaves_out(ctx, crate_name, "publish"))
}

/// Run `body` with the run's crate selection narrowed to the crates the
/// publisher `name` does not leave out ([`publisher_leaves_out`]), and
/// restore the selection after it. `None` when the publisher leaves out
/// every selected crate, so it does not run.
pub fn with_selection_for_publisher<T>(
    ctx: &mut Context,
    name: &str,
    body: impl FnOnce(&mut Context) -> T,
) -> Option<T> {
    let run_selection = ctx.options.selected_crates.clone();
    let narrowing = narrow_selection_by(ctx, |ctx, c| publisher_leaves_out(ctx, c, name));
    let result = match narrowing {
        WorkspaceNarrowing::AllSkipped(_) => None,
        _ => Some(body(ctx)),
    };
    ctx.options.selected_crates = run_selection;
    result
}

/// Leave out of the run's crate selection every selected crate for which
/// `leaves_out` gives a reason.
fn narrow_selection_by(
    ctx: &mut Context,
    leaves_out: impl Fn(&Context, &str) -> Option<String>,
) -> WorkspaceNarrowing {
    let selected: Vec<String> = ctx
        .config
        .selected_crates(&ctx.options.selected_crates)
        .into_iter()
        .map(|c| c.name.clone())
        .collect();
    let mut reasons = Vec::new();
    let mut kept = Vec::new();
    for c in selected {
        match leaves_out(ctx, &c) {
            Some(reason) => reasons.push(reason),
            None => kept.push(c),
        }
    }
    if reasons.is_empty() {
        WorkspaceNarrowing::Unchanged
    } else if kept.is_empty() {
        WorkspaceNarrowing::AllSkipped(reasons)
    } else {
        ctx.options.selected_crates = kept;
        WorkspaceNarrowing::Narrowed(reasons)
    }
}
