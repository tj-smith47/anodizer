use anodizer_core::config::{is_false_spelling, is_true_spelling};
use anodizer_core::context::Context;
use anyhow::{Context as _, Result, bail};

use crate::release_body::resolve_make_latest;
use crate::should_mark_prerelease;

/// Emit once-per-run warnings about workspace-level nightly configuration
/// combinations that are technically valid but operationally surprising.
///
/// Reports the gotcha that `nightly.draft = true`
/// combined with `nightly.keep_single_release = true` leaves no published
/// nightly release in a non-draft state, because each run replaces the prior
/// draft before it can be promoted.
pub(crate) fn validate_nightly_config(ctx: &Context, log: &anodizer_core::log::StageLogger) {
    if !ctx.is_nightly() {
        return;
    }
    let Some(nightly_cfg) = ctx.config.nightly.as_ref() else {
        return;
    };
    // keep_single_release (or retention.keep_last:1) + draft leaves no
    // promoted nightly: each run replaces the prior draft before it publishes.
    if nightly_cfg.draft == Some(true) && nightly_cfg.resolved_keep_last() == Some(1) {
        log.warn(
            "nightly with both draft=true and a keep_last:1 retention \
             (keep_single_release) — no published nightly release will exist \
             (each run replaces a prior draft)",
        );
    }
}

/// Validate release flag combinations that are mutually exclusive and would
/// produce conflicting behavior if both are set.
///
/// Returns `Err` when the combination is invalid; `Ok(())` otherwise.
pub(crate) fn validate_release_flags(
    release_cfg: &anodizer_core::config::ReleaseConfig,
    crate_name: &str,
) -> Result<()> {
    if release_cfg.resolved_replace_existing_draft() && release_cfg.resolved_use_existing_draft() {
        bail!(
            "release: crate '{}': cannot set both replace_existing_draft and \
             use_existing_draft — replace deletes drafts that use_existing_draft needs",
            crate_name
        );
    }
    Ok(())
}

/// Resolve the `skip_upload` decision for one crate's release.
///
/// Accepts a template (`{{ .IsSnapshot }}`, etc.) that renders to one of
/// `true` / `false` / `auto` / `1` / `0` / "". `auto` resolves as:
/// skip when the run is a snapshot. Any other rendered value bails with
/// the actionable error message.
pub(crate) fn resolve_skip_upload(
    ctx: &Context,
    release_cfg: &anodizer_core::config::ReleaseConfig,
    crate_name: &str,
) -> Result<bool> {
    let Some(s) = release_cfg.skip_upload.as_ref() else {
        return Ok(false);
    };
    let rendered = if s.is_template() {
        ctx.render_template(s.as_str()).with_context(|| {
            format!(
                "release: render skip_upload template '{}' for crate '{}'",
                s.as_str(),
                crate_name
            )
        })?
    } else {
        s.as_str().to_string()
    };
    let value = rendered.trim();
    if is_true_spelling(value) {
        Ok(true)
    } else if is_false_spelling(value) || value.is_empty() {
        Ok(false)
    } else if value.eq_ignore_ascii_case("auto") {
        Ok(ctx.is_snapshot())
    } else {
        bail!(
            "release: invalid skip_upload value '{value}' for crate '{crate_name}' \
             (expected one of: true/false/auto/1/0, or a template that renders to one of those)"
        )
    }
}

/// Resolved boolean/enum flags for one crate's release, computed once and
/// threaded through the dry-run path and the live SCM backend dispatch.
pub(crate) struct ResolvedReleaseFlags {
    pub(crate) draft: bool,
    pub(crate) prerelease: bool,
    pub(crate) skip_upload: bool,
    pub(crate) replace_existing_draft: bool,
    pub(crate) replace_existing_artifacts: bool,
    pub(crate) make_latest: Option<octocrab::repos::releases::MakeLatest>,
    pub(crate) target_commitish: Option<String>,
    pub(crate) discussion_category_name: Option<String>,
    pub(crate) include_meta: bool,
    pub(crate) use_existing_draft: bool,
    /// Nightly retention: keep the N newest nightly releases and delete the
    /// rest (+ their tags) AFTER the new release is created and published.
    /// `Some(1)` is the rolling-single-release case (the `keep_single_release`
    /// alias). Resolved from `NightlyConfig::resolved_keep_last` (which folds in
    /// the legacy alias and its precedence). Only honored on `--nightly` runs,
    /// and only acted on by the GitHub backend.
    pub(crate) retention_keep_last: Option<usize>,
    /// Nightly `publish_repo`: `(owner, repo)` to redirect the release to a
    /// repo other than the source. Only honored on `--nightly` runs.
    pub(crate) publish_repo_override: Option<(String, String)>,
}

/// Resolve all release flags from config + CLI overrides for one crate.
pub(crate) fn resolve_release_flags(
    ctx: &Context,
    release_cfg: &anodizer_core::config::ReleaseConfig,
    crate_name: &str,
    tag: &str,
) -> Result<ResolvedReleaseFlags> {
    let skip_upload = resolve_skip_upload(ctx, release_cfg, crate_name)?;
    let target_commitish = release_cfg
        .target_commitish
        .as_ref()
        .map(|tc| ctx.render_template(tc))
        .transpose()
        .with_context(|| {
            format!(
                "release: render target_commitish for crate '{}'",
                crate_name
            )
        })?;
    // Nightly overrides: `nightly.draft` (Some(v) wins over `release.draft`)
    // — only meaningful when `is_nightly()`.
    let nightly_cfg = ctx.config.nightly.as_ref();
    let draft = if ctx.is_nightly()
        && let Some(d) = nightly_cfg.and_then(|n| n.draft)
    {
        d
    } else {
        release_cfg.resolved_draft()
    };
    // Retention (keep_last:N) and publish_repo are nightly-only. The
    // resolved_keep_last() helper applies the back-compat precedence
    // (retention block wins over the keep_single_release alias, which maps
    // to keep_last:1) — the single source of truth for the backend sweep.
    let retention_keep_last = if ctx.is_nightly() {
        nightly_cfg.and_then(|n| n.resolved_keep_last())
    } else {
        None
    };
    // A fixed `nightly.tag_name` is a ROLLING tag: every run moves it onto the
    // new commit and re-creates the release on it. The second run therefore
    // always finds the prior run's assets on that release, which the
    // existing-assets pre-check refuses to overwrite unless replacement is
    // permitted — so a rolling nightly would fail on every run but the first.
    // Fixing the tag IS the opt-in to replacing what the last run left.
    let nightly_rolling_tag = ctx.is_nightly()
        && nightly_cfg
            .and_then(|n| n.tag_name.as_deref())
            .is_some_and(|t| !t.trim().is_empty());
    let publish_repo_override = if ctx.is_nightly() {
        nightly_cfg
            .and_then(|n| n.publish_repo.as_deref())
            .and_then(|s| s.split_once('/'))
            .map(|(o, r)| (o.to_string(), r.to_string()))
    } else {
        None
    };
    // `prerelease` / `make_latest` do NOT fall through to `release.*` on a
    // nightly run, because both of that block's unset values are wrong here:
    // `release.prerelease` unset is `false`, and `auto` cannot rescue it
    // either — `auto` reads the cut tag, so a fixed `nightly.tag_name` parses
    // as no semver and answers `false` too. `release.make_latest` unset means
    // GitHub's own default, which IS latest. Falling through would publish
    // every nightly as the stable release. The nightly block's own fields
    // override these defaults when set, matching `nightly.draft`.
    let (prerelease, make_latest) = if ctx.is_nightly() {
        let cfg = nightly_cfg;
        (
            cfg.and_then(|n| n.prerelease).unwrap_or(true),
            match cfg.and_then(|n| n.make_latest.as_ref()) {
                Some(m) => resolve_make_latest(&Some(m.clone()), |s| ctx.render_template(s))?,
                None => Some(octocrab::repos::releases::MakeLatest::False),
            },
        )
    } else {
        let prerelease = should_mark_prerelease(&release_cfg.prerelease, tag);
        let make_latest =
            resolve_make_latest(&release_cfg.make_latest, |s| ctx.render_template(s))?;
        (
            prerelease,
            shared_repository_make_latest(ctx, crate_name, tag, prerelease, make_latest)?,
        )
    };
    // A nightly release lives for a night: `retention_keep_last` deletes it,
    // and GitHub deletes the release's Announcements Discussion with it. The
    // Discussion still consumed a number from the repository's shared
    // issue / PR / discussion sequence, and a deleted one is never reissued —
    // so announcing every nightly burns a number per track per night,
    // permanently. A release the next run deletes must not announce.
    let discussion_category_name = if ctx.is_nightly() {
        if release_cfg.discussion_category_name.is_some() {
            ctx.logger("release").status(&format!(
                "withheld discussion_category_name for crate '{}' — nightly run \
                 (retention deletes the release, and the number its Discussion \
                 took from the issue/PR sequence is never reissued)",
                crate_name
            ));
        }
        None
    } else {
        release_cfg.discussion_category_name.clone()
    };
    Ok(ResolvedReleaseFlags {
        draft,
        prerelease,
        skip_upload,
        replace_existing_draft: release_cfg.resolved_replace_existing_draft(),
        replace_existing_artifacts: release_cfg.resolved_replace_existing_artifacts()
            || ctx.options.replace_existing_artifacts
            || nightly_rolling_tag,
        make_latest,
        target_commitish,
        discussion_category_name,
        include_meta: release_cfg.resolved_include_meta(),
        use_existing_draft: release_cfg.resolved_use_existing_draft(),
        retention_keep_last,
        publish_repo_override,
    })
}

/// `auto` (GitHub's `legacy`) picks latest by creation date and version
/// across every release of the repository. Where the release repository also
/// holds another tag family, that hands latest to whichever track was cut
/// from the newest commit, and a sibling's `make_latest: false` cannot keep
/// it off. There `auto` claims latest explicitly for a stable tag that is the
/// highest stable version of its own tag family ([`tops_its_tag_family`]),
/// and leaves it alone for a prerelease, an older stable tag (a hotfix on an
/// earlier line) or a re-publish of a tag the family has since passed; every
/// other value passes through. A dry run or a snapshot sends no release, so
/// there `auto` stays `legacy` and the family's tags are not read: the run
/// does not need a checkout holding them.
pub(crate) fn shared_repository_make_latest(
    ctx: &Context,
    crate_name: &str,
    tag: &str,
    prerelease: bool,
    make_latest: Option<octocrab::repos::releases::MakeLatest>,
) -> Result<Option<octocrab::repos::releases::MakeLatest>> {
    use octocrab::repos::releases::MakeLatest;
    Ok(match make_latest {
        Some(MakeLatest::Legacy) if ctx.is_dry_run() || ctx.is_snapshot() => {
            Some(MakeLatest::Legacy)
        }
        Some(MakeLatest::Legacy) if ctx.config.shares_release_repository(crate_name) => Some(
            if !prerelease && tops_its_tag_family(ctx, crate_name, tag)? {
                MakeLatest::True
            } else {
                MakeLatest::False
            },
        ),
        other => other,
    })
}

/// Whether `tag` is at or above the highest stable version among the local
/// tags of `crate_name`'s own tag family, with the repository's other
/// families left out. A tag with no version is never the family's newest.
/// Reading the tags needs a git checkout; the error says how to get one.
pub(crate) fn tops_its_tag_family(ctx: &Context, crate_name: &str, tag: &str) -> Result<bool> {
    let Ok(version) = anodizer_core::git::parse_semver_tag(tag) else {
        return Ok(false);
    };
    let universe = ctx.config.repository_universe();
    let Some(own) = universe.iter().find(|c| c.name == crate_name) else {
        return Ok(false);
    };
    let family = own.tag_family_template();
    let siblings = ctx.config.sibling_tag_families_of(&family);
    let cwd = ctx
        .options
        .project_root
        .clone()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let highest = anodizer_core::git::highest_stable_version_in_family_in(
        &cwd,
        &family,
        ctx.config.monorepo_tag_prefix(),
        &siblings,
    )
    .with_context(|| {
        format!(
            "read the tags of crate '{crate_name}' ({family}) to decide whether {tag} takes \
             latest: run from a git checkout with its tags fetched (git fetch --tags), or use \
             --dry-run"
        )
    })?;
    Ok(highest.is_none_or(|h| version >= h))
}

/// Warn when nightly retention / `publish_repo` is configured for an SCM
/// backend that does not act on it.
///
/// `nightly.retention` / `nightly.keep_single_release` and
/// `nightly.publish_repo` are only wired into the GitHub backend's release
/// sweep. On GitLab / Gitea they would silently no-op, so log a clear
/// reporter warning (not `eprintln!`) rather than let the user assume the old
/// releases are being pruned.
pub(crate) fn warn_unsupported_nightly_retention(
    log: &anodizer_core::log::StageLogger,
    backend_label: &str,
    flags: &ResolvedReleaseFlags,
) {
    if flags.retention_keep_last.is_some() {
        log.warn(&format!(
            "nightly retention (keep_last / keep_single_release) is only \
             applied on GitHub releases; it has no effect on {backend_label} \
             and prior nightly releases will NOT be pruned"
        ));
    }
    if let Some((owner, repo)) = &flags.publish_repo_override {
        log.warn(&format!(
            "nightly.publish_repo '{owner}/{repo}' is only honored on GitHub \
             releases; it has no effect on {backend_label} (the release targets \
             the configured {backend_label} repo)"
        ));
    }
}
