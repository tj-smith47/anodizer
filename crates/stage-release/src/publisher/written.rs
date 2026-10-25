//! The `github-release` rows a run records for the releases the release
//! stage wrote that no publisher pass recorded.

use anodizer_core::context::Context;
use anodizer_core::scm::ScmTokenType;

use super::{GithubReleasePublisher, GithubReleaseTarget, release_evidence};

/// The releases the release stage created or updated this run, as rollback
/// targets, each with the listing answer the stage recorded. `release_id`
/// is left `None` for [`super::capture_release_ids`].
pub(super) fn written_release_targets(ctx: &Context) -> Vec<GithubReleaseTarget> {
    ctx.stage_outputs
        .releases_written
        .iter()
        .map(|w| written_release_target(ctx, w))
        .collect()
}

/// `w` as a rollback target with the listing answer the stage recorded,
/// naming the forge the run released on when it is not GitHub.
fn written_release_target(
    ctx: &Context,
    w: &anodizer_core::context::WrittenRelease,
) -> GithubReleaseTarget {
    let mut target = GithubReleaseTarget {
        crate_name: w.crate_name.clone(),
        owner: w.owner.clone(),
        repo: w.repo.clone(),
        tag: w.tag.clone(),
        forge: (ctx.token_type != ScmTokenType::GitHub).then_some(ctx.token_type),
        ..GithubReleaseTarget::default()
    };
    target.set_draft_listing(w.drafts_listed.clone());
    target
}

/// Record a `github-release` row for the releases this run wrote that no
/// publisher pass recorded: a release stage that failed after creating its
/// draft, or a run that stopped after the release stage and before the
/// publish stage. The run's summary epilogue calls it before the run record
/// is written, so `tag rollback` finds each release the run left behind with
/// the draft listing read for it. No id is looked up here; the rollback
/// looks each release up by its tag.
pub fn record_unreported_releases(ctx: &mut Context) {
    let report = ctx.publish_report.clone().unwrap_or_default();
    let rows = unreported_release_rows(ctx, &report, &[]);
    if rows.is_empty() {
        return;
    }
    ctx.publish_report
        .get_or_insert_with(anodizer_core::publish_report::PublishReport::default)
        .results
        .extend(rows);
}

/// The targets of `releases`, one for each release: crates that share one
/// release each record it, and the row names it once, by the crate that
/// made it.
fn one_target_per_release(
    ctx: &Context,
    releases: &[&anodizer_core::context::WrittenRelease],
) -> Vec<GithubReleaseTarget> {
    let mut targets: Vec<GithubReleaseTarget> = Vec::new();
    for written in releases {
        let target = written_release_target(ctx, written);
        if !targets
            .iter()
            .any(|t| (&t.owner, &t.repo, &t.tag) == (&target.owner, &target.repo, &target.tag))
        {
            targets.push(target);
        }
    }
    targets
}

/// The `github-release` rows for the releases this run wrote that `report`
/// does not name, one per crate in a run whose crates publish in passes of
/// their own and one for the run otherwise, `in_flight` (a release the
/// release stage is still working on) among them. Each row's outcome is
/// [`written_row_outcome`] of its own releases.
pub fn unreported_release_rows(
    ctx: &Context,
    report: &anodizer_core::publish_report::PublishReport,
    in_flight: &[anodizer_core::context::WrittenRelease],
) -> Vec<anodizer_core::publish_report::PublisherResult> {
    use anodizer_core::publish_report::PublisherResult;
    if ctx.is_dry_run() || ctx.is_snapshot() {
        return Vec::new();
    }
    let per_crate = !anodizer_core::crate_scope::publish_pass_crates(ctx).is_empty();
    let mut rows: Vec<(Option<String>, Vec<&anodizer_core::context::WrittenRelease>)> = Vec::new();
    for written in ctx.stage_outputs.releases_written.iter().chain(in_flight) {
        let crate_name = per_crate.then(|| written.crate_name.clone());
        match rows.iter_mut().find(|(name, _)| *name == crate_name) {
            Some((_, releases)) => releases.push(written),
            None => rows.push((crate_name, vec![written])),
        }
    }
    rows.into_iter()
        .filter(|(crate_name, _)| {
            !report.results.iter().any(|row| {
                row.name == GithubReleasePublisher::PUBLISHER_NAME && row.crate_name == *crate_name
            })
        })
        .map(|(crate_name, releases)| PublisherResult {
            name: GithubReleasePublisher::PUBLISHER_NAME.to_string(),
            group: GithubReleasePublisher::PUBLISHER_GROUP,
            required: GithubReleasePublisher::PUBLISHER_REQUIRED,
            outcome: written_row_outcome(&releases),
            evidence: Some(release_evidence(
                ctx,
                one_target_per_release(ctx, &releases),
            )),
            entry_skips: Vec::new(),
            entry_owners: Default::default(),
            crate_name,
        })
        .collect()
}

/// The outcome of a `github-release` row the run record takes from the
/// releases the release stage wrote: succeeded when the stage finished
/// every one of them, failed when it left one behind (its error is above,
/// or the run was ended before it finished). The one reader of such a
/// row's outcome: a stage-wide flag would fail a crate whose release was
/// published because a later crate's failed.
fn written_row_outcome(
    releases: &[&anodizer_core::context::WrittenRelease],
) -> anodizer_core::publish_report::PublisherOutcome {
    use anodizer_core::publish_report::PublisherOutcome;
    if releases.iter().all(|w| w.finished) {
        PublisherOutcome::Succeeded
    } else {
        PublisherOutcome::Failed(
            "the release stage did not finish this release (its error is above, or the run \
             was ended)"
                .to_string(),
        )
    }
}
