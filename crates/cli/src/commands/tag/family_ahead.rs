use super::*;

/// The tags a lockstep bump cuts: the run's own `new_tag`, then one per
/// sibling family, each with the previous tag of its family.
///
/// A sibling family whose newest tag already carries `new_version` or a
/// higher one is refused before any file is written: the shared version
/// was planned from the first family's tags, and cutting the sibling at
/// that version would put its newest tag below one it already holds. An
/// explicit `--version` (`version_forced`) is a hotfix or re-cut the
/// operator asked for by number and is not refused.
pub(crate) fn lockstep_tags_to_cut(
    new_tag: &str,
    old_tag: &str,
    new_version: &str,
    base: &ResolvedConfig,
    sibling_prefixes: &[String],
    version_forced: bool,
    previous_tag_of: impl Fn(&ResolvedConfig) -> Result<Option<String>>,
) -> Result<Vec<(String, Option<String>)>> {
    let mut tags = vec![(
        new_tag.to_string(),
        (!old_tag.is_empty()).then(|| old_tag.to_string()),
    )];
    let planned = git::parse_semver(new_version)?;
    for prefix in sibling_prefixes {
        let family_cfg = ResolvedConfig {
            tag_prefix: prefix.clone(),
            custom_tag: None,
            ..base.clone()
        };
        let prev = previous_tag_of(&family_cfg)?;
        if !version_forced
            && let Some(newest) = prev.as_deref()
            && let Some(newest_version) = tag_version(&family_cfg, newest)
            && newest_version >= planned
        {
            return Err(FamilyAhead(family_ahead_message(
                new_version,
                prefix,
                newest,
                &newest_version,
            ))
            .into());
        }
        tags.push((format!("{prefix}{new_version}"), prev));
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

/// The refusal for a family whose newest tag is at or above the version a
/// shared bump planned, with the remedy that moves the shared version past it.
pub(crate) fn family_ahead_message(
    planned: &str,
    prefix: &str,
    newest: &str,
    newest_version: &git::SemVer,
) -> String {
    format!(
        "cannot tag version {planned}: tag family '{}' already holds {newest}; set \
         [workspace.package].version above {}, or pass --version",
        git::prefix_tag_template(prefix),
        newest_version.normalized_version_string(),
    )
}

/// One warning per tag family a shared bump would cut below its own newest
/// tag, read from the checkout's tags: each family of a lockstep repository,
/// and each family of a release group that merges crates taking the one
/// `[workspace.package].version`, against the version the shared bump starts
/// from (the higher of that field and the first family's newest tag).
/// Empty outside a git checkout.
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
    let families: Vec<Vec<String>> = match detect_repo_shape(root, Some(config), workspace.as_ref())
    {
        RepoShape::Lockstep => vec![lockstep_tag_prefixes(config, &base.tag_prefix)],
        RepoShape::PerCrate(groups) => groups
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
        RepoShape::Single | RepoShape::FlatAggregate(_) => Vec::new(),
    };
    let newest_of = |prefix: &str| {
        let cfg = ResolvedConfig {
            tag_prefix: prefix.to_string(),
            custom_tag: None,
            ..base.clone()
        };
        find_previous_tag(root, &cfg, config.git.as_ref(), None)
            .ok()
            .flatten()
            .and_then(|tag| tag_version(&cfg, &tag).map(|v| (tag, v)))
    };
    let mut warnings = Vec::new();
    for prefixes in families.iter().filter(|p| p.len() > 1) {
        let start = [shared.clone(), newest_of(&prefixes[0]).map(|(_, v)| v)]
            .into_iter()
            .flatten()
            .max();
        let Some(start) = start else { continue };
        for prefix in &prefixes[1..] {
            if let Some((tag, version)) = newest_of(prefix)
                && version > start
            {
                warnings.push(format!(
                    "tag family '{}' already holds {tag}, above the shared version {}: \
                     `anodizer tag` refuses a shared bump that does not pass it; set \
                     [workspace.package].version above {}, or pass --version",
                    git::prefix_tag_template(prefix),
                    start.normalized_version_string(),
                    version.normalized_version_string(),
                ));
            }
        }
    }
    warnings
}
