//! The standalone `anodizer preflight` command: seeds the version this tree
//! would release, runs the one engine, and prints the report as text or JSON.

use std::path::PathBuf;

use anodizer_core::context::Context;
use anodizer_core::env_preflight::EnvPreflightReport;
use anodizer_core::git::{TagPosition, TagSource};
use anodizer_core::log::{StageLogger, Verbosity};
use anodizer_stage_publish::reconcile_report::ReconcileRowJson;
use anyhow::Result;

use super::{PreflightScope, run_engine};

pub struct PreflightOpts {
    pub config_override: Option<PathBuf>,
    pub json: bool,
    pub skip: Vec<String>,
    /// `--publishers` allowlist: mirrors `release --publishers` so the
    /// standalone canary can validate the exact publish-time stages a
    /// publisher-scoped release runs (e.g. the npm-provenance job's
    /// `--publishers npm`), including the stages that self-skip when a
    /// publisher is deselected.
    pub publishers: Vec<String>,
    pub publish_only: bool,
    pub token: Option<String>,
    pub quiet: bool,
    pub verbose: bool,
    pub debug: bool,
}

/// Point the context at the version this tree would release.
///
/// A tag the operator declared, or one HEAD carries, already names it. On any
/// other tree the context resolved the LAST release, so the publisher probes
/// would report on a version nobody will publish; the plan `anodizer tag`
/// would cut replaces it. With no release signal the current version stays
/// and the run says so.
///
/// A git failure while planning keeps the current version, the same way
/// [`super::reconcile_sweep`] keeps probing when it cannot place the tag: an
/// unanswerable question must not turn the report into an abort.
///
/// A plan `anodizer tag` would refuse because a sibling tag family already
/// holds the planned version or a higher one
/// ([`crate::commands::tag::FamilyAhead`]) stops the run too.
///
/// A shallow checkout whose history does not reach the last tag is refused
/// as well. The plan would start from no tag at all and
/// keep the manifest version — the one the LAST release published — and every
/// crate changed since then would probe as `diverged`. That answer is wrong
/// with certainty, so the run stops before any probe and names the remedy
/// ([`shallow_checkout_refusal`]). A shallow clone deep enough to hold the
/// last tag plans the same bump a full clone plans and is not refused, and
/// neither is a shallow checkout of a repository that has never been tagged:
/// the tag is missing from the truncated history, so the push remote's tag
/// listing decides ([`shallow_history_hides_a_tag`]) — a remote holding no
/// tag of any family the config declares means there is no last release to
/// reach, and the plan cuts the first version the way a full clone would.
fn seed_planned_version(
    ctx: &mut Context,
    config_override: Option<&std::path::Path>,
    log: &StageLogger,
) -> Result<()> {
    let Some(git_info) = ctx.git_info.as_ref() else {
        return Ok(());
    };
    if git_info.tag_source == TagSource::Declared {
        return Ok(());
    }
    let tag = git_info.tag.clone();
    let root = ctx.project_dir();
    let position = anodizer_core::git::tag_position_in(&root, &tag)
        .map_err(|e| format!("could not locate tag {tag} relative to HEAD: {e:#}"));
    // A tag the truncated history still reaches plans correctly; only a tag
    // the history does not reach (or cannot be placed) is the wrong plan.
    if anodizer_core::git::is_shallow_clone_in(&root)
        && shallow_history_hides_a_tag(&root, &ctx.config, &position, log)
    {
        anyhow::bail!(shallow_checkout_refusal());
    }
    let plan = match position {
        Ok(TagPosition::AtHead) => Ok(None),
        Ok(_) => match crate::commands::tag::plan_next_version(config_override, log) {
            Err(e) if e.is::<crate::commands::tag::FamilyAhead>() => return Err(e),
            Ok(next) => {
                // With a plan, the skipped lines name crates left out of it
                // and the probes use the planned versions, so only a run
                // with no plan at all keeps the current version.
                for line in &next.skipped {
                    if next.plan.is_some() {
                        log.verbose(line);
                    } else {
                        log.verbose(&format!(
                            "{line}; publisher probes use the current version {}",
                            ctx.version()
                        ));
                    }
                }
                ctx.no_release_signal = next.plan.is_none();
                Ok(next.plan)
            }
            Err(e) => Err(format!("could not plan the next version: {e:#}")),
        },
        Err(e) => Err(e),
    };
    match plan {
        Ok(None) => {}
        Ok(Some(plan)) => {
            let Ok(semver) = anodizer_core::git::parse_semver_tag(&plan.new_tag) else {
                log.verbose(&format!(
                    "planned tag {} is not semver; publisher probes use the current version {}",
                    plan.new_tag,
                    ctx.version()
                ));
                return Ok(());
            };
            log.verbose(&format!(
                "HEAD is not tagged; publisher probes use the planned version {} ({} → {})",
                plan.new_version,
                if plan.old_tag.is_empty() {
                    "(none)"
                } else {
                    plan.old_tag.as_str()
                },
                plan.new_tag
            ));
            if let Some(git_info) = ctx.git_info.as_mut() {
                git_info.tag = plan.new_tag;
                git_info.semver = semver;
                git_info.previous_tag = (!plan.old_tag.is_empty()).then_some(plan.old_tag);
            }
            ctx.planned_crate_versions = plan.crate_versions;
            ctx.populate_git_vars();
        }
        Err(reason) => log.verbose(&format!(
            "{reason}; publisher probes use the current version {}",
            ctx.version()
        )),
    }
    Ok(())
}

/// Whether a shallow checkout's truncated history is hiding the last tag
/// from the plan.
///
/// A tag at `HEAD` or behind it is reached and plans correctly. A tag that
/// resolves elsewhere, or cannot be placed, is not. A tag that does not
/// resolve at all is either cut off by the truncation or never cut: a
/// remote's listing tells the two apart, so a remote holding a tag of a
/// family the plan releases in ([`in_a_planned_tag_family`]) hides one, a
/// remote holding none has no last release to reach, and a listing that
/// fails is treated as hiding one — the plan is refused rather than guessed.
/// The remote consulted is the push remote `anodizer tag` plans from
/// ([`anodizer_core::git::release_remote_in`]); a checkout without it is
/// asked of every remote it has, and one with no remote at all cannot be
/// asked, so it is refused the same way.
fn shallow_history_hides_a_tag(
    root: &std::path::Path,
    config: &anodizer_core::config::Config,
    position: &std::result::Result<TagPosition, String>,
    log: &StageLogger,
) -> bool {
    match position {
        Ok(TagPosition::AtHead | TagPosition::AncestorOfHead) => false,
        Ok(TagPosition::UnrelatedToHead) | Err(_) => true,
        Ok(TagPosition::Missing) => {
            let push_remote = anodizer_core::git::release_remote_in(root, config);
            let remotes = if anodizer_core::git::has_remote_in(root, &push_remote) {
                vec![push_remote]
            } else {
                anodizer_core::git::remote_names_in(root)
            };
            if remotes.is_empty() {
                log.verbose(&no_remote_note());
                return true;
            }
            let families = crate::commands::tag::planned_tag_family_templates(root, config);
            for remote in &remotes {
                match anodizer_core::git::list_remote_tag_names_in(root, remote) {
                    Ok(names) => {
                        if names
                            .iter()
                            .any(|name| in_a_planned_tag_family(config, &families, name))
                        {
                            return true;
                        }
                    }
                    Err(e) => {
                        log.verbose(&unlistable_remote_note(remote, &e));
                        return true;
                    }
                }
            }
            false
        }
    }
}

/// Whether `tag` is a release tag of one of `families`, the templates the
/// plan cuts in, each with and without `monorepo.tag_prefix`.
///
/// The context's own tag cannot answer this on a checkout holding no tag: it
/// is the synthetic `v0.0.0` there, whatever family the repository releases
/// under.
fn in_a_planned_tag_family(
    config: &anodizer_core::config::Config,
    families: &[String],
    tag: &str,
) -> bool {
    let monorepo = config.monorepo_tag_prefix();
    families.iter().any(|family| {
        anodizer_core::git::tag_in_family(tag, family, monorepo)
            || anodizer_core::git::tag_in_family(tag, family, None)
    })
}

/// The verbose note for a shallow checkout whose remote could not be
/// listed.
pub(super) fn unlistable_remote_note(remote: &str, error: &dyn std::fmt::Display) -> String {
    format!(
        "could not list tags on remote '{remote}' ({error}); a shallow checkout \
         cannot tell a never-tagged repository from a truncated one"
    )
}

/// The verbose note for a shallow checkout that has no remote to ask.
pub(super) fn no_remote_note() -> String {
    "this checkout has no remote whose tags could be listed; a shallow checkout \
     cannot tell a never-tagged repository from a truncated one"
        .to_string()
}

/// The abort for a shallow checkout whose history does not reach the last
/// tag, quoted on `docs/site/content/docs/general/preflight.md`.
pub(crate) fn shallow_checkout_refusal() -> String {
    "preflight: this checkout is shallow and HEAD's history does not reach the last tag, so \
     the version this tree would release cannot be planned; fetch the whole history \
     (actions/checkout fetch-depth: 0, or git fetch --unshallow) and re-run"
        .to_string()
}

/// Standalone `anodizer preflight`: load the config, derive the version this
/// tree would release, run the engine, and exit non-zero when anything is
/// wrong. Same engine the release pipeline runs before any stage.
pub fn run(opts: PreflightOpts) -> Result<()> {
    let log = StageLogger::new(
        "preflight",
        Verbosity::from_flags(opts.quiet, opts.verbose, opts.debug),
    );
    // `observe` keeps the shared init from aborting on what the report
    // itself carries (a missing token) or on the tree's shape (an untagged
    // HEAD). The run mode stays live: a dry-run or snapshot context would
    // make the publisher half skip the crates.io probes and the
    // `cargo publish --dry-run` simulation, and a CI job that passes
    // `--skip=preflight` to the release relies on this command for them.
    let ctx_opts = anodizer_core::context::ContextOptions {
        skip_stages: opts.skip.clone(),
        publisher_allowlist: opts.publishers.clone(),
        token: opts.token.clone(),
        quiet: opts.quiet,
        verbose: opts.verbose,
        debug: opts.debug,
        observe: true,
        ..Default::default()
    };
    let (_config, mut ctx) = crate::commands::helpers::init_merge_stage_ctx(
        opts.config_override.as_deref(),
        ctx_opts,
        &log,
    )?;
    // The workspaces' `skip:` lists reach preflight through the same reader
    // the release uses, so a skipped publisher asks for no credential here
    // either. Preflight has no `--workspace`; the release prints the warning
    // for an entry a run of several workspaces cannot apply.
    let workspace_skip = crate::commands::helpers::workspace_skips_for_run(
        &mut ctx.config,
        None,
        &[],
        "preflight",
        |_| false,
        &log,
    )?;
    crate::commands::helpers::merge_skip_stages(
        &mut ctx.options.skip_stages,
        &workspace_skip.tokens,
    );
    ctx.options.workspace_run_skip =
        crate::commands::helpers::workspace_run_skip(workspace_skip, &opts.skip);
    anodizer_stage_publish::packed_entries::refuse_unownable_entries(&ctx.config)?;
    seed_planned_version(&mut ctx, opts.config_override.as_deref(), &log)?;

    let scope = if opts.publish_only {
        PreflightScope::PublishOnly
    } else {
        PreflightScope::Full
    };
    // `--json` owns stdout and keeps stderr to the failures: the engine's
    // status lines go quiet, the error register and any `-v` detail stay.
    let engine_log = if opts.json && !opts.verbose && !opts.debug {
        StageLogger::new("preflight", Verbosity::Quiet)
    } else {
        log.clone()
    };
    let outcome = run_engine(&mut ctx, scope, &engine_log)?;

    if opts.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&PreflightJson {
                environment: &outcome.environment,
                publishers: outcome.publishers.as_ref(),
                reconcile: outcome.reconcile.to_json_rows(),
            })?
        );
    }
    if !outcome.ok() {
        anyhow::bail!(outcome.failure_message());
    }
    Ok(())
}

/// `--json` shape: the environment report's keys stay at the top level (so
/// existing consumers keep reading the same fields) with the publisher
/// report and the reconcile table added alongside as their own keys.
#[derive(serde::Serialize)]
struct PreflightJson<'a> {
    #[serde(flatten)]
    environment: &'a EnvPreflightReport,
    publishers: Option<&'a anodizer_core::preflight::PreflightReport>,
    reconcile: Vec<ReconcileRowJson>,
}
