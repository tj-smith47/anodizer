use super::*;

/// Where `anodizer tag` reads a family's tags: the repository root, its
/// `git:` block, and what the remote holds, listed once per run.
#[derive(Clone, Copy)]
pub(crate) struct TagReads<'a> {
    pub(crate) root: &'a Path,
    pub(crate) git_config: Option<&'a GitConfig>,
    pub(crate) remote: &'a git::RemoteTags,
}

impl TagReads<'_> {
    /// The tag a bump of `cfg`'s family starts from ([`find_previous_tag`]).
    pub(crate) fn previous_tag(&self, cfg: &ResolvedConfig) -> Result<Option<String>> {
        find_previous_tag(self.root, cfg, self.git_config, self.remote, Unheld::Refuse)
    }

    /// [`Self::previous_tag`] for a version label that reads no commit
    /// window: a remote tag whose commit this clone lacks is taken by name.
    pub(crate) fn previous_tag_name(&self, cfg: &ResolvedConfig) -> Result<Option<String>> {
        find_previous_tag(self.root, cfg, self.git_config, self.remote, Unheld::Name)
    }

    /// The highest version tag of the family `prefix` names, prereleases
    /// included, whatever `git.tag_sort` and `tag_context` say, read by the
    /// one reader of a family's tags ([`git::family_tag_versions_in`]): this
    /// clone's tags and the remote's together, the remote's names deciding
    /// when it was listed ([`git::FamilyTag::counts`]). `siblings` are the
    /// templates of the other families beside it.
    pub(crate) fn newest_of_family(
        &self,
        prefix: &str,
        siblings: &[String],
    ) -> Result<FamilyNewest> {
        let template = git::prefix_tag_template(prefix);
        let newest = |tags: Vec<git::FamilyTag>| {
            tags.into_iter()
                .max_by(|a, b| git::cmp_tag_versions((&a.version, &a.tag), (&b.version, &b.tag)))
        };
        let (counted, local_only): (Vec<_>, Vec<_>) =
            git::family_tag_versions_in(self.root, self.remote, &template, None, siblings)?
                .into_iter()
                .partition(git::FamilyTag::counts);
        let local_only = newest(local_only);
        let local_only_at_head = match &local_only {
            Some(t) => git::tag_position_in(self.root, &t.tag)? == git::TagPosition::AtHead,
            None => false,
        };
        Ok(FamilyNewest {
            template,
            counted: newest(counted),
            local_only,
            local_only_at_head,
        })
    }
}

/// A family's newest tag ([`TagReads::newest_of_family`]): the one that
/// counts, and the highest tag only this clone holds beside a listed remote.
pub(crate) struct FamilyNewest {
    template: String,
    pub(crate) counted: Option<git::FamilyTag>,
    local_only: Option<git::FamilyTag>,
    local_only_at_head: bool,
}

impl FamilyNewest {
    /// The warning for a tag only this clone holds at or above `version`,
    /// which the remote's names leave out of the family's newest tag.
    pub(crate) fn local_only_warning(&self, version: &git::SemVer) -> Option<String> {
        let tag = self.local_only.as_ref().filter(|t| t.version >= *version)?;
        Some(format!(
            "tag family '{}' holds {} in this clone only, not on the remote; the remote's tags \
             decide the shared version, so it is not counted; if it was withdrawn on the remote, \
             delete it here with git tag -d {}",
            self.template, tag.tag, tag.tag
        ))
    }

    /// Whether the tag [`Self::local_only_warning`] names is `version`'s own
    /// tag at HEAD: a run that makes no bump commit reuses it, so its warning
    /// waits for the writeback plan ([`take_local_only_at_head`]).
    fn warning_waits_for_the_plan(&self, version: &git::SemVer) -> bool {
        self.local_only_at_head
            && self
                .local_only
                .as_ref()
                .is_some_and(|t| t.version == *version)
    }

    fn warn_or_defer(&self, version: &git::SemVer, log: &StageLogger) {
        let Some(warning) = self.local_only_warning(version) else {
            return;
        };
        if self.warning_waits_for_the_plan(version) {
            LOCAL_ONLY_AT_HEAD.with(|h| h.borrow_mut().push(warning));
        } else {
            log.warn(&warning);
        }
    }
}

thread_local! {
    static LOCAL_ONLY_AT_HEAD: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The local-only warnings [`lockstep_tags_to_cut`] held back for a tag of
/// the planned version at HEAD. [`super::refuse_writes_over_edits`] prints
/// them when the plan makes a bump commit, which collides with that tag; a
/// run that tags HEAD itself reuses the tag and drops them.
pub(crate) fn take_local_only_at_head() -> Vec<String> {
    LOCAL_ONLY_AT_HEAD.with(|h| std::mem::take(&mut *h.borrow_mut()))
}

/// Stop before any write when a tag the run would cut is already in this
/// clone at a commit other than the one the run tags and the listed remote
/// `remote` does not hold it: a tag left by a run that never pushed, or one
/// withdrawn on the remote for a re-cut. The tag cannot be created over it,
/// so a real run stops here, before the bump commit; a dry run warns `would
/// stop: …`.
///
/// Such a tag at the current HEAD is reused when the run tags HEAD itself,
/// and collides when the run makes a bump commit, which only the writeback's
/// plan pass knows: it is held for [`super::refuse_writes_over_edits`],
/// which stops the run the same way when the plan changes a file.
pub(crate) fn refuse_an_unpushed_tag<'t>(
    root: &Path,
    remote_tags: &git::RemoteTags,
    remote: &str,
    tags: impl IntoIterator<Item = &'t str>,
    dry_run: bool,
    log: &StageLogger,
) -> Result<()> {
    UNPUSHED_AT_HEAD.with(|h| h.borrow_mut().clear());
    let Some(names) = remote_tags.names() else {
        return Ok(());
    };
    for tag in tags {
        if names.contains(tag) {
            continue;
        }
        let collides = match git::tag_position_in(root, tag)? {
            git::TagPosition::Missing => false,
            git::TagPosition::AtHead => {
                UNPUSHED_AT_HEAD.with(|h| h.borrow_mut().push(unpushed_tag_message(tag, remote)));
                false
            }
            git::TagPosition::AncestorOfHead | git::TagPosition::UnrelatedToHead => true,
        };
        if collides {
            return super::stop_or_warn_dry_run(
                dry_run,
                log,
                anodizer_core::error_class::deterministic_msg(unpushed_tag_message(tag, remote)),
            );
        }
    }
    Ok(())
}

thread_local! {
    /// The refusal for each tag the run would cut that this clone holds at
    /// HEAD and the remote does not, read once the plan pass says whether
    /// the run makes a bump commit.
    static UNPUSHED_AT_HEAD: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The refusal for the first tag [`refuse_an_unpushed_tag`] found at HEAD,
/// taken once: a bump commit would move HEAD past it.
pub(crate) fn take_unpushed_tag_at_head() -> Option<String> {
    UNPUSHED_AT_HEAD.with(|h| std::mem::take(&mut *h.borrow_mut()).into_iter().next())
}

/// The refusal for a tag this clone holds that the remote does not hold and
/// the run cannot create at the commit it tags, naming both remedies.
pub(crate) fn unpushed_tag_message(tag: &str, remote: &str) -> String {
    format!(
        "tag {tag} already exists in this clone and the remote '{remote}' does not hold it, so \
         the run cannot cut it; if it is a release, push it (git push {remote} {tag}); if it was \
         withdrawn, delete it (git tag -d {tag})"
    )
}

/// How the run that asks for a shared bump treats `--version`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum VersionFlag {
    /// Not passed; the refusal names it as a remedy.
    Unset,
    /// Passed: a hotfix or re-cut the operator asked for by number.
    Given,
    /// The bare per-crate loop refuses it, so no remedy names it.
    Refused,
}

/// The templates of every family in `prefixes` but `prefix`.
fn other_templates(prefixes: &[String], prefix: &str) -> Vec<String> {
    prefixes
        .iter()
        .filter(|p| *p != prefix)
        .map(|p| git::prefix_tag_template(p))
        .collect()
}

/// The tags a lockstep bump cuts: the run's own `new_tag`, then one per
/// sibling family, each with the previous tag of its family.
///
/// A sibling family whose highest tag ([`TagReads::newest_of_family`])
/// already carries `new_version` or a higher one is refused before any file
/// is written (a tag only this clone holds beside a listed remote is named
/// in a warning on `log` and not refused, as the remote's names decide): the shared version was planned from the first family's tags,
/// and cutting the sibling at that version would put its newest tag below
/// one it already holds. An explicit `--version` ([`VersionFlag::Given`]) is
/// a hotfix or re-cut the operator asked for by number and is not refused.
#[allow(clippy::too_many_arguments)]
pub(crate) fn lockstep_tags_to_cut(
    new_tag: &str,
    old_tag: &str,
    new_version: &str,
    base: &ResolvedConfig,
    sibling_prefixes: &[String],
    version: VersionFlag,
    reads: TagReads<'_>,
    log: &StageLogger,
) -> Result<Vec<(String, Option<String>)>> {
    let mut tags = vec![(
        new_tag.to_string(),
        (!old_tag.is_empty()).then(|| old_tag.to_string()),
    )];
    LOCAL_ONLY_AT_HEAD.with(|h| h.borrow_mut().clear());
    let planned = git::parse_semver(new_version)?;
    let families: Vec<String> = std::iter::once(base.tag_prefix.clone())
        .chain(sibling_prefixes.iter().cloned())
        .collect();
    if version != VersionFlag::Given {
        let own = reads.newest_of_family(
            &base.tag_prefix,
            &other_templates(&families, &base.tag_prefix),
        )?;
        own.warn_or_defer(&planned, log);
    }
    for prefix in sibling_prefixes {
        let family_cfg = ResolvedConfig {
            tag_prefix: prefix.clone(),
            custom_tag: None,
            ..base.clone()
        };
        if version != VersionFlag::Given {
            let newest = reads.newest_of_family(prefix, &other_templates(&families, prefix))?;
            if let Some(counted) = newest.counted.as_ref().filter(|t| t.version >= planned) {
                return Err(FamilyAhead(family_ahead_message(
                    new_version,
                    prefix,
                    counted,
                    version,
                ))
                .into());
            }
            newest.warn_or_defer(&planned, log);
        }
        tags.push((
            format!("{prefix}{new_version}"),
            reads.previous_tag(&family_cfg)?,
        ));
    }
    Ok(tags)
}

/// The refusal of a shared bump below a family's newest tag, typed so the
/// standalone preflight stops on it: the tag it would plan is one `tag`
/// refuses, an answer known with certainty.
#[derive(Debug)]
pub(crate) struct FamilyAhead(String);

impl std::fmt::Display for FamilyAhead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FamilyAhead {}

/// The remedy that moves the shared version past `newest`, naming
/// `--version` only where the shape honours it.
fn past_newest_remedy(newest: &git::SemVer, version: VersionFlag) -> String {
    format!(
        "set [workspace.package].version above {}{}",
        newest.normalized_version_string(),
        if version == VersionFlag::Refused {
            ""
        } else {
            ", or pass --version"
        }
    )
}

/// The refusal for a family whose newest tag is at or above the version a
/// shared bump planned, with the remedy that moves the shared version past
/// it. A tag only the remote holds is named with the fetch that brings it.
pub(crate) fn family_ahead_message(
    planned: &str,
    prefix: &str,
    newest: &git::FamilyTag,
    version: VersionFlag,
) -> String {
    format!(
        "cannot tag version {planned}: tag family '{}' already holds {}{}; {}",
        git::prefix_tag_template(prefix),
        newest.tag,
        where_held(newest),
        past_newest_remedy(&newest.version, version),
    )
}

/// Where a family's newest tag is held, when that is not this clone: a tag
/// only the remote holds is named with the fetch that brings it. A tag only
/// this clone holds beside a listed remote does not count
/// ([`git::FamilyTag::counts`]) and is named by
/// [`FamilyNewest::local_only_warning`].
fn where_held(newest: &git::FamilyTag) -> &'static str {
    if newest.fetched {
        ""
    } else {
        " on the remote, which this clone has not fetched (git fetch --tags)"
    }
}

/// One warning per tag family a shared bump would cut below its own newest
/// tag, read as `anodizer tag` reads it (this clone's tags and the remote's
/// together, [`TagReads`]): each family of a lockstep repository, and each
/// family of a release group that merges crates taking the one
/// `[workspace.package].version`, against the version the shared bump starts
/// from (the higher of that field and the first family's bump base). In every
/// repository shape, one warning says so when no remote names the release
/// repository and one when the remote cannot be listed. Empty outside a git
/// checkout.
pub(crate) fn families_ahead_warnings(config: &Config, root: &Path) -> Vec<String> {
    if !git::is_git_repo_in(root) {
        return Vec::new();
    }
    let workspace = load_workspace(root).ok().flatten();
    let shared = workspace
        .as_ref()
        .and_then(|ws| ws.workspace_package_version.as_deref())
        .and_then(|v| git::parse_semver(v).ok());
    let base = ResolvedConfig::from_config(config, &TagOpts::default());
    let (families, version): (Vec<Vec<String>>, VersionFlag) =
        match detect_repo_shape(root, Some(config), workspace.as_ref()) {
            RepoShape::Lockstep => (
                vec![lockstep_tag_prefixes(config, &base.tag_prefix)],
                VersionFlag::Unset,
            ),
            RepoShape::PerCrate(groups) => (
                groups
                    .iter()
                    .map(|group| {
                        let mut prefixes: Vec<String> = Vec::new();
                        for c in group {
                            let p = git::per_crate_tag_prefix(&c.name, &c.tag_family_template());
                            if !prefixes.contains(&p) {
                                prefixes.push(p);
                            }
                        }
                        prefixes
                    })
                    .collect(),
                VersionFlag::Refused,
            ),
            RepoShape::Single | RepoShape::FlatAggregate(_) => (Vec::new(), VersionFlag::Unset),
        };
    let choice = git::release_remote_choice_in(root, config);
    let remote = git::RemoteTags::read_rehearsal(root, &choice.name);
    let mut warnings: Vec<String> = choice
        .fallback_warning()
        .into_iter()
        .chain(remote.unreadable_warning())
        .collect();
    let families: Vec<&Vec<String>> = families.iter().filter(|p| p.len() > 1).collect();
    if families.is_empty() {
        return warnings;
    }
    let reads = TagReads {
        root,
        git_config: config.git.as_ref(),
        remote: &remote,
    };
    for prefixes in families {
        let first = ResolvedConfig {
            tag_prefix: prefixes[0].clone(),
            custom_tag: None,
            ..base.clone()
        };
        let bump_base = reads
            .previous_tag(&first)
            .ok()
            .flatten()
            .and_then(|tag| tag_version(&first, &tag));
        let Some(start) = [shared.clone(), bump_base].into_iter().flatten().max() else {
            continue;
        };
        for prefix in &prefixes[1..] {
            let Ok(family) = reads.newest_of_family(prefix, &other_templates(prefixes, prefix))
            else {
                continue;
            };
            warnings.extend(family.local_only_warning(&start));
            if let Some(newest) = family.counted.as_ref()
                && newest.version > start
            {
                warnings.push(format!(
                    "tag family '{}' already holds {}{}, above the shared version {}: \
                     `anodizer tag` refuses a shared bump that does not pass it; {}",
                    git::prefix_tag_template(prefix),
                    newest.tag,
                    where_held(newest),
                    start.normalized_version_string(),
                    past_newest_remedy(&newest.version, version),
                ));
            }
        }
    }
    warnings
}
