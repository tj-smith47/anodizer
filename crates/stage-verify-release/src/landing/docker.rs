//! The docker landing check: every image reference the run pushed, asked
//! of its registry and held to the digest the push recorded.

use anodizer_core::context::Context;
use anodizer_core::log::StageLogger;

use super::{
    Landed, LandingProbes, not_visible_warns, probe_with_propagation, result_tail, warn_landing,
};

/// How many asks a digest mismatch gets before the ladder ends. One re-ask
/// covers a registry still catching up on an overwrite; the shared
/// propagation window belongs to every remaining target.
const MISMATCH_ASKS: usize = 2;

/// Probe the registry for every image reference this run PUSHED.
/// Returns whether at least one reference was probed.
///
/// Docker is not a `publish_report` participant, so the targets come from the
/// artifacts: an image artifact carries the pushed marker exactly when its
/// push returned OK, which leaves a snapshot, a dry run and a `skip_push:`
/// manifest out and survives a `--publish-only` rehydration from the
/// preserved `artifacts.json`.
///
/// A reference whose push recorded a digest is held to it: a registry serving
/// the tag at DIFFERENT content means the tag this release named now resolves
/// to an image the release did not build, which a plain presence question
/// would pass. That mismatch always goes to `issues`. A tag the registry does
/// not serve goes to `issues` under `verify_release.not_visible: fail` and to
/// `warnings` otherwise, and a registry that could not be asked always goes
/// to `warnings`.
pub(super) fn check_docker_landing(
    ctx: &Context,
    log: &StageLogger,
    probes: &LandingProbes<'_>,
    issues: &mut Vec<String>,
    warnings: &mut Vec<String>,
) -> bool {
    // Every other axis is gated by its own publisher's selection. Docker's
    // targets come from artifacts that carry their pushed marker across a
    // `--publish-only` rehydration, so without this gate a leg told to leave
    // the registry alone would still ask it.
    if ctx.publisher_deselected("docker") {
        log.verbose(&ctx.deselected_reason("docker"));
        return false;
    }
    let pushed = ctx.artifacts.pushed_images();
    if pushed.is_empty() {
        log.verbose("no image was pushed to a registry this run — nothing to probe");
        return false;
    }
    let mut visible: Vec<String> = Vec::new();
    let mut absent = 0usize;
    let mut served_other = 0usize;
    let mut unverifiable = 0usize;
    let mut waited = 0usize;
    for image in &pushed {
        let coords = format!("docker: {}", image.reference);
        let registry = crate::registry::image_registry(&image.reference);
        // What the last ask actually saw, so an absence can be told apart
        // from a tag that resolves to different content without asking the
        // registry a second time.
        let served: std::cell::RefCell<Option<String>> = std::cell::RefCell::new(None);
        let mismatched_asks = std::cell::Cell::new(0usize);
        let outcome =
            probe_with_propagation(
                &coords,
                &registry,
                &probes.propagation,
                log,
                || match (probes.docker_manifest)(&image.reference) {
                    Ok(Some(digest)) => {
                        let matched = image
                            .digest
                            .as_deref()
                            .is_none_or(|want| crate::registry::digests_match(want, &digest));
                        *served.borrow_mut() = Some(digest);
                        if !matched {
                            mismatched_asks.set(mismatched_asks.get() + 1);
                            // A tag serving other content is a fixed answer,
                            // not propagation. One re-ask covers a registry
                            // still catching up on an overwrite; past that,
                            // re-asking only spends the window every other
                            // target is queued behind.
                            anyhow::ensure!(
                                mismatched_asks.get() < MISMATCH_ASKS,
                                "the registry serves this tag at a digest \
                                 other than the one pushed"
                            );
                        }
                        Ok(matched)
                    }
                    Ok(None) => {
                        *served.borrow_mut() = None;
                        Ok(false)
                    }
                    Err(e) => Err(e),
                },
            );
        waited += usize::from(outcome.waited);
        let got = served.into_inner();
        let want = image.digest.as_deref();
        let mismatched = match (got.as_deref(), want) {
            (Some(got), Some(want)) => !crate::registry::digests_match(want, got),
            _ => false,
        };
        match outcome.landed {
            Landed::Yes => visible.push(image.reference.clone()),
            // The tag this release named now resolves to an image the release
            // did not build — definitive whichever way the ladder ended.
            _ if mismatched => {
                served_other += 1;
                issues.push(format!(
                    "docker: {} was pushed as {} but {registry} serves {}",
                    image.reference,
                    want.unwrap_or_default(),
                    got.as_deref().unwrap_or_default()
                ));
            }
            Landed::No => {
                absent += 1;
                let finding = format!(
                    "docker: {} reported pushed but is not visible on {registry}",
                    image.reference
                );
                if ctx.config.verify_release.not_visible_fails() {
                    issues.push(finding);
                } else {
                    warn_landing(log, warnings, &not_visible_warns(), finding);
                }
            }
            // A registry that could not be consulted is not an absence: the
            // probe reads only the plain credentials docker stored, so a
            // private repository behind a credential helper answers 401 to a
            // push that succeeded. It never fails a release whose
            // one-way-door publishers have already run.
            Landed::Unknown(e) => {
                unverifiable += 1;
                warn_landing(
                    log,
                    warnings,
                    "unverifiable docker landing not gating the release",
                    format!(
                        "docker: could not confirm {} on {registry}: {e:#}",
                        image.reference
                    ),
                );
            }
        }
    }
    // The images that verified are reported whatever the others answered, with
    // each other answer counted in the one trailing clause. `not confirmed`,
    // the other lines' word for absent or unaskable, is left out here: the
    // two are counted apart.
    let notes: Vec<String> = [
        (absent, "not visible"),
        (unverifiable, "unverifiable"),
        (served_other, "at another digest"),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, what)| format!("{n} {what}"))
    .collect();
    let tail = result_tail(
        waited,
        pushed.len(),
        (!notes.is_empty()).then(|| notes.join(", ")),
    );
    // A run can push to more than one registry, so naming only the first
    // would credit another registry's images to it.
    let mut registries: Vec<String> = pushed
        .iter()
        .map(|i| crate::registry::image_registry(&i.reference))
        .collect();
    registries.sort();
    registries.dedup();
    let registries = registries.join(", ");
    if pushed.len() == 1 && visible.len() == 1 {
        log.status(&format!(
            "docker: {} visible on {registries}{tail}",
            visible[0]
        ));
    } else {
        log.status(&format!(
            "docker: {}/{} visible on {registries}{tail}",
            visible.len(),
            anodizer_core::text::count_noun(pushed.len(), "pushed image", "pushed images")
        ));
    }
    true
}
