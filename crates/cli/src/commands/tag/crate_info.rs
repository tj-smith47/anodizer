use super::*;

/// When `--crate` is specified, look up the crate in top-level crates and
/// workspace crates.  Returns the tag prefix (from `tag_template`) and the
/// crate's `path` so change detection can be scoped to that directory.
///
/// `None` only for an UNKNOWN crate name (the caller validates and errors
/// first). A known crate whose template has no extractable prefix resolves
/// to the canonical `<name>-v` fallback family via
/// [`git::per_crate_tag_prefix`] — the same family the per-crate engine and
/// the changelog's crate selection scan, so `--crate` never silently
/// switches a crate to the repo-level `v` namespace.
///
/// Takes the command's single shared config load rather than re-loading:
/// every `load_config` re-emits the load-time legacy-alias warnings, so a
/// second load doubled them on the `--crate` path.
pub(crate) fn load_crate_tag_info(
    config: &anodizer_core::config::Config,
    crate_name: &str,
) -> Option<CrateTagInfo> {
    let crate_cfg = config.find_crate(crate_name)?;

    let tag_prefix = git::per_crate_tag_prefix(&crate_cfg.name, &crate_cfg.tag_family_template());
    let version_sync = crate_cfg
        .version_sync
        .as_ref()
        .and_then(|vs| vs.enabled)
        .unwrap_or(false);
    let version_files = resolve_version_files(Some(crate_cfg), Some(config));
    Some(CrateTagInfo {
        tag_prefix,
        path: crate_cfg.path.clone(),
        version_sync,
        version_files,
    })
}

/// The version `tag` carries as a tag of the family `anodizer tag` creates
/// for `cfg` (`<tag_prefix><version>`), read through the same template
/// matcher and parser as the base listing [`git::find_previous_tag_in`] picks from.
pub(crate) fn tag_version(cfg: &ResolvedConfig, tag: &str) -> Option<git::SemVer> {
    git::family_tag_version(tag, &git::prefix_tag_template(&cfg.tag_prefix), None, &[])
}

/// [`tag_version`] of a tag the version is bumped from, an error when the tag
/// carries no version of the family.
pub(crate) fn tag_base_version(cfg: &ResolvedConfig, tag: &str) -> Result<git::SemVer> {
    tag_version(cfg, tag).ok_or_else(|| {
        refusal!(
            "previous tag '{tag}' is not a version tag of '{}'",
            git::prefix_tag_template(&cfg.tag_prefix)
        )
    })
}

/// Find the previous tag for version derivation, among the tags of the
/// repository at `root`.
///
/// When the remote was listed, its names decide: a tag only this clone holds
/// (withdrawn on the remote for a re-cut, or never pushed) does not count.
/// A newer tag of the family only the remote holds is the previous tag when
/// this clone holds its commit ([`remote_only_previous_tag`]): it is read
/// at the commit the listing names ([`git::read_listed_tag_in`]), so the
/// commit window and the changelog read it with no ref created, and a real
/// `tag` or `bump` fetches it once at its end ([`fetch_listed_tags`]).
///
/// `Unheld::Name` reads a remote tag whose commit the clone lacks by its name
/// alone, for a version label that reads no commit window (a branch outside
/// `release_branches`); `Unheld::Refuse` stops the run on it.
pub(crate) fn find_previous_tag(
    root: &Path,
    cfg: &ResolvedConfig,
    git_config: Option<&GitConfig>,
    remote: &git::RemoteTags,
    unheld: Unheld,
) -> Result<Option<String>> {
    let skip_prereleases = git_config
        .and_then(|gc| gc.tag_sort.as_deref())
        .unwrap_or("-version:refname")
        == "smartsemver"
        && !cfg.prerelease;
    let mut tags = match cfg.tag_context.as_str() {
        "branch" => git::get_branch_semver_tags_in(root, &cfg.tag_prefix, git_config, None)?,
        _ => git::get_all_semver_tags_in(root, &cfg.tag_prefix, git_config, None)?,
    };
    if let Some(tag) = remote_only_previous_tag(
        root,
        cfg,
        git_config,
        remote,
        &tags,
        skip_prereleases,
        unheld,
    )? {
        return Ok(Some(tag));
    }
    if let Some(names) = remote.names() {
        tags.retain(|t| names.contains(t));
    }

    if skip_prereleases {
        // When targeting a non-prerelease version, skip prerelease candidates
        // so the changelog base points at the previous stable release rather
        // than an intervening beta or RC.
        for tag in tags {
            if let Some(sv) = tag_version(cfg, &tag)
                && !sv.is_prerelease()
            {
                return Ok(Some(tag));
            }
        }
        return Ok(None);
    }

    Ok(tags.into_iter().next())
}

/// What [`find_previous_tag`] makes of a remote tag whose commit this clone
/// does not hold.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unheld {
    /// Stop the run: a bump from an older tag would plan a version the remote
    /// already holds, and a bump from no tag would read as a first release.
    Refuse,
    /// Take the tag by its name, for a label that reads no commit window.
    Name,
}

/// The remote's newest tag of `cfg`'s family above every tag in `local`
/// (the clone's candidates), when this clone holds no ref for it. A tag
/// whose commit the clone holds is recorded at that commit and returned;
/// one whose commit it lacks is handled as `unheld` says. Under
/// `tag_context: branch` a tag whose commit is not behind HEAD sits on
/// another branch and is skipped, and an unheld one is skipped too.
fn remote_only_previous_tag(
    root: &Path,
    cfg: &ResolvedConfig,
    git_config: Option<&GitConfig>,
    remote: &git::RemoteTags,
    local: &[String],
    skip_prereleases: bool,
    unheld: Unheld,
) -> Result<Option<String>> {
    let Some(names) = remote.names() else {
        return Ok(None);
    };
    let branch = cfg.tag_context == "branch";
    let candidates = git::semver_tags_among(
        names.iter().map(String::as_str),
        &cfg.tag_prefix,
        git_config,
        None,
    )?;
    for tag in candidates {
        if skip_prereleases && tag_version(cfg, &tag).is_some_and(|v| v.is_prerelease()) {
            continue;
        }
        if local.contains(&tag) {
            return Ok(None);
        }
        let Some((remote_name, commit)) = remote.commit_of(&tag) else {
            continue;
        };
        if git::holds_commit_in(root, commit) {
            if branch
                && !matches!(
                    git::tag_position_in(root, commit)?,
                    git::TagPosition::AtHead | git::TagPosition::AncestorOfHead
                )
            {
                continue;
            }
            git::read_listed_tag_in(root, remote_name, &tag, commit);
            return Ok(Some(tag));
        }
        if branch {
            continue;
        }
        if unheld == Unheld::Name {
            return Ok(Some(tag));
        }
        refuse!(
            "the remote '{remote_name}' holds tag {tag}, whose commit this clone has not \
             fetched, so the next version cannot be planned from it; fetch the tags \
             (git fetch --tags {remote_name}), then run again"
        );
    }
    Ok(None)
}

/// Fetch the tags [`find_previous_tag`] read from the remote's listing, one
/// fetch per remote, so the clone holds the tag a real run planned from. A
/// fetch that fails warns: the run has already planned from the commit.
pub(crate) fn fetch_listed_tags(log: &StageLogger) {
    for failure in git::fetch_listed_tags() {
        log.warn(&failure);
    }
}

pub(crate) fn branch_matches(branch: &str, patterns: &[String]) -> bool {
    for pattern in patterns {
        // Try exact match first
        if branch == pattern {
            return true;
        }
        // Try regex match (anchored to prevent partial matches)
        if let Ok(re) = Regex::new(&format!("^{}$", pattern))
            && re.is_match(branch)
        {
            return true;
        }
    }
    false
}
