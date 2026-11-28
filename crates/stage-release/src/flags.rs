use anodizer_core::config::{CrateConfig, is_false_spelling, is_true_spelling};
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
            shared_repository_make_latest(
                ctx,
                crate_name,
                tag,
                prerelease,
                make_latest,
                TagReader::Release,
            )?,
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
    reader: TagReader,
) -> Result<Option<octocrab::repos::releases::MakeLatest>> {
    use octocrab::repos::releases::MakeLatest;
    Ok(match make_latest {
        Some(MakeLatest::Legacy) if ctx.is_dry_run() || ctx.is_snapshot() => {
            Some(MakeLatest::Legacy)
        }
        // Unset is GitHub's default, latest, so it is held off too.
        Some(MakeLatest::Legacy) | None
            if ctx.config.shares_release_repository(crate_name)
                && outside_the_lockstep_owners_family(ctx, crate_name) =>
        {
            Some(MakeLatest::False)
        }
        Some(MakeLatest::Legacy) if ctx.config.shares_release_repository(crate_name) => Some(
            if !prerelease && tops_its_tag_family(ctx, crate_name, tag, reader)? {
                MakeLatest::True
            } else {
                MakeLatest::False
            },
        ),
        other => other,
    })
}

/// Whether `crate_name` takes `[workspace.package].version` beside the crate
/// that holds latest for that version, under another tag family
/// ([`lockstep_latest_owner`], with this run's release skips). A crate that
/// writes its own version releases on its own cadence and is never outside
/// the family.
pub(crate) fn outside_the_lockstep_owners_family(ctx: &Context, crate_name: &str) -> bool {
    let universe = ctx.config.repository_universe();
    let Some(own) = universe.iter().copied().find(|c| c.name == crate_name) else {
        return false;
    };
    let skipped = |c: &CrateConfig| release_skipped_in_this_run(ctx, c);
    lockstep_latest_owner(&universe, &ctx.project_dir(), own, skipped)
        .is_some_and(|owner| owner.tag_family_template() != own.tag_family_template())
}

/// Whether this run makes no release for `c`: the release stage recorded
/// it as skipped, the run's skips or the crate's workspace skip turn it off,
/// or its own `release.skip` renders true. The crate's release block is read
/// from the repository's universe, so a crate a workspace overlay left out
/// of `crates` is read the same.
fn release_skipped_in_this_run(ctx: &Context, c: &CrateConfig) -> bool {
    use anodizer_core::crate_scope::{release_gate_skips, release_skip_configured};
    ctx.stage_outputs
        .release_skipped_crates
        .iter()
        .any(|n| n == &c.name)
        || release_skip_configured(ctx, &c.name)
        || c.release
            .as_ref()
            .is_some_and(|r| matches!(release_gate_skips(ctx, &c.name, r), Ok(true)))
}

/// The crate whose tag family takes latest for the shared version of `own`.
/// A lockstep workspace cuts every family at one version from one commit,
/// so latest belongs to one family: that of the first crate of `universe`
/// (repository order, the owner order of the release-owner rule) with a
/// `release:` block naming `own`'s release repository, that takes
/// `[workspace.package].version` under `root`, and whose release `skipped`
/// does not turn off. `None` when `own` writes its own version, or when
/// every such crate's release is skipped.
pub fn lockstep_latest_owner<'a>(
    universe: &[&'a CrateConfig],
    root: &std::path::Path,
    own: &CrateConfig,
    skipped: impl Fn(&CrateConfig) -> bool,
) -> Option<&'a CrateConfig> {
    let takes_the_shared_version = |c: &CrateConfig| {
        anodizer_core::config::inherited_package_version(&root.join(&c.path)).is_some()
    };
    let repo = |c: &CrateConfig| {
        c.release
            .as_ref()
            .and_then(|r| r.github.as_ref())
            .map(|g| (g.owner.clone(), g.name.clone()))
    };
    if !takes_the_shared_version(own) {
        return None;
    }
    universe.iter().copied().find(|c| {
        c.release.is_some() && repo(c) == repo(own) && takes_the_shared_version(c) && !skipped(c)
    })
}

/// The command reading a tag family's tags, which decides the remedy its
/// error names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TagReader {
    Release,
    Promote,
}

impl TagReader {
    /// The logger a warning about the tag read goes under.
    fn stage(self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::Promote => "promote",
        }
    }

    fn remedy(self) -> &'static str {
        match self {
            // A release dry run sends no release, so it reads no tags.
            Self::Release => ", or use --dry-run",
            // A promote dry run flips nothing, so it is no way to promote.
            Self::Promote => " and run promote again",
        }
    }
}

/// One crate's tag family in its release repository: the crate's tag
/// template, the monorepo prefix and the families of the repository's other
/// crates. [`TagFamily::version_of`] is the one test of whether a tag belongs
/// to it, used by both the promote selectors and the latest decision.
pub(crate) struct TagFamily {
    crate_name: String,
    template: String,
    monorepo_prefix: Option<String>,
    siblings: Vec<String>,
}

impl TagFamily {
    pub(crate) fn of_crate(ctx: &Context, krate: &anodizer_core::config::CrateConfig) -> Self {
        let template = krate.tag_family_template();
        Self {
            crate_name: krate.name.clone(),
            siblings: ctx.config.sibling_tag_families_of(&template),
            monorepo_prefix: ctx.config.monorepo_tag_prefix().map(str::to_string),
            template,
        }
    }

    /// The family of `crate_name`; `None` for a crate outside the
    /// repository's crates.
    pub(crate) fn of(ctx: &Context, crate_name: &str) -> Option<Self> {
        ctx.config
            .repository_universe()
            .iter()
            .find(|c| c.name == crate_name)
            .map(|c| Self::of_crate(ctx, c))
    }

    /// The version of `tag` when it is a tag of this family.
    pub(crate) fn version_of(&self, tag: &str) -> Option<anodizer_core::git::SemVer> {
        anodizer_core::git::family_tag_version(
            tag,
            &self.template,
            self.monorepo_prefix.as_deref(),
            &self.siblings,
        )
    }

    /// The family's highest stable tag among the checkout's tags and the
    /// release remote's together ([`anodizer_core::git::family_tag_versions_in`],
    /// the one reader `anodizer tag` and `check config` read too, the
    /// remote's names deciding when it was listed
    /// ([`anodizer_core::git::FamilyTag::counts`]); nightly tags left out),
    /// or `None` when it has only prereleases. Holding no
    /// tag of the family at all is an error: a shallow clone
    /// without its tags would otherwise read as a family with no stable
    /// release, and every tag would take latest. `purpose` completes "read
    /// the tags of crate '<name>' (<family>) to …".
    pub(crate) fn newest_stable(
        &self,
        ctx: &Context,
        purpose: &str,
        reader: TagReader,
    ) -> Result<Option<(String, anodizer_core::git::SemVer)>> {
        let cwd = ctx.project_dir();
        let what = format!(
            "read the tags of crate '{}' ({}) to {purpose}",
            self.crate_name, self.template
        );
        let remedy = format!(
            "run from a git checkout with its tags fetched (git fetch --tags){}",
            reader.remedy()
        );
        let remote = ctx.remote_tags(reader.stage());
        let tags = anodizer_core::git::family_tag_versions_in(
            &cwd,
            &remote,
            &self.template,
            self.monorepo_prefix.as_deref(),
            &self.siblings,
        )
        .with_context(|| format!("{what}: {remedy}"))?;
        if tags.is_empty() {
            bail!(
                "{what}: {} holds no tag of the family; {remedy}",
                anodizer_core::path_util::display_path(&cwd)
            );
        }
        Ok(tags
            .into_iter()
            .filter(|t| t.counts() && !t.version.is_prerelease())
            .map(|t| (t.tag, t.version))
            .max_by(|a, b| a.1.cmp(&b.1)))
    }
}

/// Whether `tag` is at or above the highest stable tag of `crate_name`'s own
/// tag family ([`TagFamily::newest_stable`]), with the repository's other
/// families left out. A tag outside the family is never its newest. Reading
/// the tags needs a git checkout holding them; the error says how to get one.
pub(crate) fn tops_its_tag_family(
    ctx: &Context,
    crate_name: &str,
    tag: &str,
    reader: TagReader,
) -> Result<bool> {
    let Some(family) = TagFamily::of(ctx, crate_name) else {
        return Ok(false);
    };
    let Some(version) = family.version_of(tag) else {
        return Ok(false);
    };
    let newest =
        family.newest_stable(ctx, &format!("decide whether {tag} takes latest"), reader)?;
    Ok(newest.is_none_or(|(_, h)| version >= h))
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
