use super::*;
use std::collections::HashSet;

/// The major the pre-1.0 demotion reads: that of the version a unit's next
/// tag is computed from, the higher of the previous tag's version and the
/// manifest version, with `initial_version` standing for the tag when the
/// unit has none yet. A missing tag is never read as major 0.
pub(crate) fn bump_base_major(
    cfg: &ResolvedConfig,
    prev_tag: Option<&str>,
    manifest: Option<&str>,
) -> u64 {
    let tag = match prev_tag {
        Some(t) => tag_version(cfg, t),
        None => git::parse_semver(&cfg.initial_version).ok(),
    };
    let manifest = manifest.and_then(|v| git::parse_semver(v).ok());
    [tag, manifest]
        .into_iter()
        .flatten()
        .map(|v| v.major)
        .max()
        .unwrap_or(0)
}

/// Whether the run tags past "no changes since the last tag".
pub(crate) fn forced_without_changes(cfg: &ResolvedConfig) -> bool {
    if cfg.prerelease {
        cfg.force_without_changes_pre
    } else {
        cfg.force_without_changes
    }
}

/// The paths a unit's window is read over. A unit spanning the config's
/// directory (no paths, or one naming it) reads every commit when that
/// directory is the top of the repository: a pathspec of `.` there would
/// drop a commit that changes no file, and an empty commit is a common way
/// to ask for a release (`git commit --allow-empty -m "chore: release #minor"`).
/// Below the top it reads the commits touching that directory, as a
/// project in a subdirectory of a larger repository needs.
fn window_paths<'a>(root: &Path, paths: &[&'a str]) -> Vec<&'a str> {
    let names_root = |path: &str| matches!(path.trim_end_matches('/'), "" | ".");
    if !paths.is_empty() && !paths.iter().any(|p| names_root(p)) {
        paths.to_vec()
    } else if git::is_repository_top_in(root) {
        Vec::new()
    } else {
        vec!["."]
    }
}

/// Whether a commit since `tag` touches one of `paths`, or any commit at all
/// when `paths` is empty (a unit that spans the repository).
pub(crate) fn changed_since(root: &Path, tag: &str, paths: &[&str]) -> Result<bool> {
    let paths = window_paths(root, paths);
    if paths.is_empty() {
        return git::has_commits_since_tag_in(root, tag);
    }
    for path in paths {
        if git::has_changes_since_in(root, tag, path)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The bump a unit's commit window asks for: the commits since `prev_tag`
/// touching `paths` (every commit when empty), read under the unit's
/// `branch_history`, decided by [`decide_bump`] with the demotion read from
/// [`bump_base_major`].
pub(crate) fn window_decision(
    root: &Path,
    cfg: &ResolvedConfig,
    prev_tag: Option<&str>,
    paths: &[&str],
    manifest: Option<&str>,
) -> Result<BumpDecision> {
    let paths = window_paths(root, paths);
    let mut messages = Vec::new();
    if paths.is_empty() {
        messages = get_messages_for_bump(root, cfg, prev_tag, None)?;
    }
    // A commit touching two of the unit's paths is listed once per path;
    // the window counts each commit once.
    let mut seen = HashSet::new();
    for path in paths {
        for message in get_messages_for_bump(root, cfg, prev_tag, Some(path))? {
            if seen.insert((message.short_sha.clone(), message.text.clone())) {
                messages.push(message);
            }
        }
    }
    Ok(decide_bump(
        &messages,
        cfg,
        bump_base_major(cfg, prev_tag, manifest),
    ))
}

/// The crates whose files changed since their family's last tag, with
/// `depends_on` propagated, read across every crate of the config.
pub(crate) fn changed_crates(
    root: &Path,
    config: &Config,
    remote: &git::RemoteTags,
    log: &StageLogger,
) -> Result<HashSet<String>> {
    let all_known: Vec<CrateConfig> = config.crate_universe().into_iter().cloned().collect();
    Ok(crate::commands::release::detect_changed_crates_pub(
        root,
        &all_known,
        config.git.as_ref(),
        config.monorepo_tag_prefix(),
        remote.names(),
        log,
    )?
    .into_iter()
    .collect())
}

/// One release group's reading of its window: the group's tag settings, its
/// previous tag, and the bump its commits ask for (`None` when no crate of
/// the group changed).
pub(crate) struct GroupWindow {
    pub cfg: ResolvedConfig,
    pub prev_tag: Option<String>,
    pub manifest: Option<String>,
    pub decision: Option<BumpDecision>,
}

/// Read one release group as the per-crate tag engine reads it: the first
/// crate's family, the commits touching any of the group's paths, the
/// group's highest literal manifest version.
pub(crate) fn group_window(
    root: &Path,
    group: &[CrateConfig],
    cfg: &ResolvedConfig,
    reads: TagReads<'_>,
    changed: &HashSet<String>,
    version_given: bool,
) -> Result<GroupWindow> {
    let first = &group[0];
    let group_cfg = ResolvedConfig {
        tag_prefix: git::per_crate_tag_prefix(&first.name, &first.tag_family_template()),
        custom_tag: None,
        ..cfg.clone()
    };
    let prev_tag = reads.previous_tag(&group_cfg)?;
    let manifest = group_manifest_version(group, root);
    // A forced run, and an explicit `--version`, read the window even when no
    // crate of the group changed, as a single crate's run does.
    let decision = if group.iter().any(|c| changed.contains(&c.name))
        || version_given
        || forced_without_changes(&group_cfg)
    {
        let paths: Vec<&str> = group.iter().map(|c| c.path.as_str()).collect();
        Some(window_decision(
            root,
            &group_cfg,
            prev_tag.as_deref(),
            &paths,
            manifest.as_deref(),
        )?)
    } else {
        None
    };
    Ok(GroupWindow {
        cfg: group_cfg,
        prev_tag,
        manifest,
        decision,
    })
}

/// Which crates a tagging unit's bump moves.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UnitScope {
    /// The named crates (a single crate, or one release group).
    Crates(Vec<String>),
    /// Every crate: a lockstep workspace.
    EveryCrate,
    /// The repository-level tag of a repository with no single configured
    /// crate; it moves a crate only when the workspace holds one.
    SoleCrate,
}

/// The bump `anodizer tag` would decide for one tagging unit.
pub(crate) struct UnitBump {
    pub scope: UnitScope,
    pub cfg: ResolvedConfig,
    pub prev_tag: Option<String>,
    /// `None` when nothing changed since `prev_tag`.
    pub decision: Option<BumpDecision>,
    pub manifest: Option<String>,
}

/// Every tagging unit of the repository at `root`, read the way a bare
/// `anodizer tag` reads it: the same repository shape, tag families, remote
/// tags, change detection, commit windows, `branch_history`, `default_bump`
/// (`default_bump` overrides the config, as `tag --default-bump` does) and
/// pre-1.0 demotion. No release branch guard and no family-ahead check: the
/// result previews the bump, it cuts nothing.
pub(crate) struct UnitBumps {
    base: ResolvedConfig,
    remote: git::RemoteTags,
    pub units: Vec<UnitBump>,
}

impl UnitBumps {
    pub(crate) fn read(
        root: &Path,
        config: &Config,
        default_bump: Option<&str>,
        dry_run: bool,
        log: &StageLogger,
    ) -> Result<Self> {
        let opts = TagOpts {
            default_bump: default_bump.map(str::to_string),
            ..Default::default()
        };
        let base = ResolvedConfig::from_config(config, &opts);
        // A real bump writes the version `tag` then cuts at, so it reads the
        // remote as a real `tag` does.
        let remote_name = super::push_remote(None, root, config, log, false);
        let remote = git::RemoteTags::read_for_a_tag_run(
            root,
            &remote_name,
            log,
            dry_run,
            git::RemoteTags::BUMP_REMEDY,
        )?;
        let units = read_units(root, config, &base, &remote, log)?;
        Ok(UnitBumps {
            base,
            remote,
            units,
        })
    }

    /// The unit whose bump moves `crate_name`; `members` is how many
    /// packages the workspace holds.
    pub(crate) fn unit_of(&self, crate_name: &str, members: usize) -> Option<&UnitBump> {
        self.units.iter().find(|u| match &u.scope {
            UnitScope::Crates(names) => names.iter().any(|n| n == crate_name),
            UnitScope::EveryCrate => true,
            UnitScope::SoleCrate => members == 1,
        })
    }

    /// A crate no tagging unit moves, read over its own directory `rel_dir`
    /// in its own tag family, under the same tag settings.
    pub(crate) fn crate_alone(
        &self,
        root: &Path,
        config: &Config,
        crate_name: &str,
        rel_dir: &str,
        current: &str,
    ) -> Result<UnitBump> {
        let template = config
            .crate_universe()
            .into_iter()
            .find(|c| c.name == crate_name)
            .map(|c| c.tag_family_template())
            .unwrap_or_default();
        let cfg = ResolvedConfig {
            tag_prefix: git::per_crate_tag_prefix(crate_name, &template),
            custom_tag: None,
            ..self.base.clone()
        };
        let reads = TagReads {
            root,
            git_config: config.git.as_ref(),
            remote: &self.remote,
        };
        repo_unit(
            root,
            cfg,
            reads,
            &[rel_dir],
            Some(current.to_string()),
            UnitScope::Crates(vec![crate_name.to_string()]),
        )
    }
}

fn read_units(
    root: &Path,
    config: &Config,
    base: &ResolvedConfig,
    remote: &git::RemoteTags,
    log: &StageLogger,
) -> Result<Vec<UnitBump>> {
    let workspace = load_workspace(root)?;
    let reads = TagReads {
        root,
        git_config: config.git.as_ref(),
        remote,
    };
    let groups = match detect_repo_shape(root, Some(config), workspace.as_ref()) {
        RepoShape::PerCrate(groups) => groups,
        RepoShape::FlatAggregate(crates) => vec![crates],
        RepoShape::Lockstep => {
            let mut cfg = base.clone();
            if let Some(first) = lockstep_tag_prefixes(config, &cfg.tag_prefix).first() {
                cfg.tag_prefix = first.clone();
            }
            let manifest = workspace.and_then(|ws| ws.workspace_package_version);
            return Ok(vec![repo_unit(
                root,
                cfg,
                reads,
                &[],
                manifest,
                UnitScope::EveryCrate,
            )?]);
        }
        RepoShape::Single => {
            return Ok(vec![match config.crate_universe().as_slice() {
                [only] => {
                    let mut cfg = base.clone();
                    let info = load_crate_tag_info(config, &only.name);
                    let path = info.as_ref().map_or(only.path.clone(), |i| i.path.clone());
                    if let Some(info) = info {
                        cfg.tag_prefix = info.tag_prefix;
                    }
                    let manifest = crate_manifest_version(root, &path)
                        .or_else(|| workspace.and_then(|ws| ws.workspace_package_version));
                    repo_unit(
                        root,
                        cfg,
                        reads,
                        &[path.as_str()],
                        manifest,
                        UnitScope::Crates(vec![only.name.clone()]),
                    )?
                }
                _ => repo_unit(
                    root,
                    base.clone(),
                    reads,
                    &[],
                    repo_level_manifest_version(root, config),
                    UnitScope::SoleCrate,
                )?,
            }]);
        }
    };
    let changed = changed_crates(root, config, remote, log)?;
    groups
        .iter()
        .map(|group| {
            let window = group_window(root, group, base, reads, &changed, false)?;
            Ok(UnitBump {
                scope: UnitScope::Crates(group.iter().map(|c| c.name.clone()).collect()),
                cfg: window.cfg,
                prev_tag: window.prev_tag,
                decision: window.decision,
                manifest: window.manifest,
            })
        })
        .collect()
}

/// The `[package].version` of the crate at `path`, the version a single
/// crate's first tag starts from.
pub(crate) fn crate_manifest_version(root: &Path, path: &str) -> Option<String> {
    anodizer_stage_build::version_sync::read_cargo_version(root, path).ok()
}

/// The manifest version of a repository whose config declares no crate:
/// the root package's `[package].version`, else the Cargo workspace's
/// `[workspace.package].version`. `None` once the config declares a crate,
/// whose own manifest is read instead.
pub(crate) fn repo_level_manifest_version(root: &Path, config: &Config) -> Option<String> {
    if !config.crate_universe().is_empty() {
        return None;
    }
    let dir = repo_level_manifest_dir(config)?;
    anodizer_stage_build::version_sync::read_cargo_version_opt(root, &dir)
        .ok()
        .flatten()
        .or_else(|| {
            load_workspace(root)
                .ok()
                .flatten()?
                .workspace_package_version
        })
}

/// A unit read through the single-crate and lockstep paths of `tag`: the
/// previous tag of `cfg`'s family, the no-changes check over `paths`, then
/// the window's bump.
pub(crate) fn repo_unit(
    root: &Path,
    cfg: ResolvedConfig,
    reads: TagReads<'_>,
    paths: &[&str],
    manifest: Option<String>,
    scope: UnitScope,
) -> Result<UnitBump> {
    let prev_tag = reads.previous_tag(&cfg)?;
    let changed = match prev_tag.as_deref() {
        Some(tag) => changed_since(root, tag, paths)? || forced_without_changes(&cfg),
        None => true,
    };
    let decision = if changed {
        Some(window_decision(
            root,
            &cfg,
            prev_tag.as_deref(),
            paths,
            manifest.as_deref(),
        )?)
    } else {
        None
    };
    Ok(UnitBump {
        scope,
        cfg,
        prev_tag,
        decision,
        manifest,
    })
}
