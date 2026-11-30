use super::*;
use std::collections::HashMap;

/// The next version `anodizer tag` would cut for one tagging unit.
pub(crate) struct TagPlan {
    /// The tag to create, prefix included (`v1.3.0`, `core-v1.3.0`).
    pub new_tag: String,
    /// The bare version the tag carries (`1.3.0`, `1.3.0-rc`).
    pub new_version: String,
    /// The tag the plan bumps from; empty on a first tag.
    pub old_tag: String,
    /// The version each crate would carry after the writeback, keyed by
    /// crate name. Every crate in a lockstep or single-crate repository;
    /// only the crates of a changed group in a per-crate one.
    pub crate_versions: HashMap<String, String>,
    /// How the version was chosen, printed as `part=`.
    pub chosen: Chosen,
}

/// How a cut's version was chosen, the `part=` value `tag` prints and the
/// part `bump` previews.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Chosen {
    /// The previous tag bumped by this level.
    Bump(BumpKind),
    /// The family's first tag.
    Initial,
    /// An explicit `--version`, or a custom tag.
    Custom,
    /// A manifest version ahead of the tag the bump would cut.
    Manifest,
}

impl Chosen {
    /// The `part=` value: `major`, `minor`, `patch`, `initial`, `custom` or
    /// `manifest`.
    pub(crate) fn part(self) -> String {
        match self {
            Chosen::Bump(kind) => kind.to_string(),
            Chosen::Initial => "initial".to_string(),
            Chosen::Custom => "custom".to_string(),
            Chosen::Manifest => "manifest".to_string(),
        }
    }
}

/// What the derivation reads once the caller has resolved the previous tag
/// and the bump its commit window asks for.
pub(crate) struct PlanInputs<'a> {
    pub cfg: &'a ResolvedConfig,
    pub prev_tag: Option<&'a str>,
    /// The bump `decide_bump` read from the commits since `prev_tag`
    /// (`BumpDecision::kind`).
    pub bump: BumpKind,
    /// The manifest version of the tagging unit (`[workspace.package].version`
    /// in lockstep mode, the crate's own `[package].version` otherwise).
    pub cargo_current_ver: Option<String>,
    /// A normalized `--version`, which bypasses the bump and the manifest guard.
    pub version_override: Option<String>,
}

/// Derive the next version from the bump signal, the manifest-ahead guard and
/// an explicit override. `None` means nothing asks for a release: no bump
/// signal, the manifest is not ahead of the previous tag, and no override.
pub(crate) fn planned_version(
    inputs: PlanInputs<'_>,
    log: &StageLogger,
) -> Result<Option<TagPlan>> {
    let PlanInputs {
        cfg,
        prev_tag,
        bump,
        cargo_current_ver,
        version_override,
    } = inputs;

    // A manually-bumped manifest strictly ahead of the previous tag is itself
    // a release signal — the operator has set the next version — so autotag
    // never stalls at the old tag after a manual `cargo set-version`.
    let cargo_ahead = manifest_version_ahead(
        cargo_current_ver.as_deref(),
        prev_tag
            .and_then(|t| tag_version(cfg, t))
            .map(|p| (p.major, p.minor, p.patch)),
    );

    // An explicit `--version` is itself the release signal, so it tags
    // regardless of any per-commit bump directive.
    if bump == BumpKind::None && !cargo_ahead && version_override.is_none() {
        return Ok(None);
    }

    // With no previous tag, `initial_version` IS the first tag (matching
    // github-tag-action), so it is not bumped.
    let (new_major, new_minor, new_patch, old_tag_str) = if let Some(prev) = prev_tag {
        let base = tag_base_version(cfg, prev)?;
        let (maj, min, pat) = apply_bump(base.major, base.minor, base.patch, &bump);
        (maj, min, pat, prev)
    } else {
        let base = initial_base(cfg);
        (base.major, base.minor, base.patch, "")
    };

    let mut new_version = suffixed(cfg, new_major, new_minor, new_patch);
    let mut chosen = if prev_tag.is_some() {
        Chosen::Bump(bump)
    } else {
        Chosen::Initial
    };

    // A manifest version already higher than the tag-derived one wins, so
    // autotag never downgrades a manual bump. Computed even under `--version`
    // so the override warning can name the value it overrides.
    if let Some(cargo_ver) = cargo_current_ver
        && manifest_version_ahead(Some(&cargo_ver), Some((new_major, new_minor, new_patch)))
    {
        if version_override.is_none() {
            log.status(&format!(
                "Cargo.toml version {} > tag-derived {}, using Cargo.toml version",
                cargo_ver, new_version
            ));
        }
        new_version = cargo_ver;
        if prev_tag.is_some() {
            chosen = Chosen::Manifest;
        }
    }

    if let Some(pinned) = version_override {
        chosen = Chosen::Custom;
        if pinned != new_version {
            log.warn(&format!(
                "--version {} overrides the derived version {} (autotag + Cargo.toml-ahead guard bypassed)",
                pinned, new_version
            ));
        }
        new_version = pinned;
    }

    Ok(Some(TagPlan {
        new_tag: format!("{}{}", cfg.tag_prefix, new_version),
        new_version,
        old_tag: old_tag_str.to_string(),
        crate_versions: HashMap::new(),
        chosen,
    }))
}

/// `initial_version`, the first tag of a family with no tag yet.
fn initial_base(cfg: &ResolvedConfig) -> git::SemVer {
    git::parse_semver_tag(&format!("{}{}", cfg.tag_prefix, cfg.initial_version)).unwrap_or(
        git::SemVer {
            major: 0,
            minor: 1,
            patch: 0,
            prerelease: None,
            build_metadata: None,
            text: None,
        },
    )
}

/// `major.minor.patch`, with the prerelease suffix when `prerelease` is on.
fn suffixed(cfg: &ResolvedConfig, major: u64, minor: u64, patch: u64) -> String {
    let version = format!("{major}.{minor}.{patch}");
    if cfg.prerelease {
        format!("{version}-{}", cfg.prerelease_suffix)
    } else {
        version
    }
}

/// The version `tag` cuts as a family's first tag: `initial_version`, or the
/// manifest's version when it is ahead of it (the `bool`). The caller decides
/// whether a release is asked for at all.
pub(crate) fn first_tag_version(cfg: &ResolvedConfig, manifest: Option<&str>) -> (String, bool) {
    let base = initial_base(cfg);
    match manifest {
        Some(m) if manifest_version_ahead(Some(m), Some((base.major, base.minor, base.patch))) => {
            (m.to_string(), true)
        }
        _ => (suffixed(cfg, base.major, base.minor, base.patch), false),
    }
}

/// The version a bare `anodizer tag` run from this tree would cut, derived
/// from the config and the tags the push remote still carries (local tags
/// when the remote cannot be listed): no `release_branches` guard and no
/// `--crate` / `--version` narrowing.
///
/// A per-crate or flat-aggregate repository plans one tag per changed group;
/// the plan returned is the highest planned version, and
/// [`TagPlan::crate_versions`] carries each changed crate's own.
/// [`NextVersion::plan`] is `None` when no unit carries a release signal,
/// and [`NextVersion::skipped`] then says why, in the words `tag` prints.
/// The tag family templates the plan above cuts in, resolved the way it
/// resolves them: each crate's own family on a per-crate or flat-aggregate
/// workspace and on a one-crate `crates:` list, the repo-level prefix
/// everywhere else. A per-crate workspace whose remote still holds a
/// repo-level `v1.0.0` from before its split does not release in that
/// family, so the question "is this tag of a family this tree releases
/// under" is answered from the plan's choice and not from both.
pub(crate) fn planned_tag_family_templates(root: &Path, config: &Config) -> Vec<String> {
    let workspace = load_workspace(root).ok().flatten();
    let crates: Vec<CrateConfig> = match detect_repo_shape(root, Some(config), workspace.as_ref()) {
        RepoShape::PerCrate(groups) => groups.into_iter().flatten().collect(),
        RepoShape::FlatAggregate(crates) => crates,
        RepoShape::Single => match config.crate_universe().as_slice() {
            [only] => vec![(*only).clone()],
            _ => Vec::new(),
        },
        RepoShape::Lockstep => {
            let prefixes = lockstep_tag_prefixes(config, config.repo_tag_prefix());
            if prefixes.is_empty() {
                return vec![format!("{}{{{{ Version }}}}", config.repo_tag_prefix())];
            }
            return prefixes
                .iter()
                .map(|p| format!("{p}{{{{ Version }}}}"))
                .collect();
        }
    };
    if crates.is_empty() {
        return vec![format!("{}{{{{ Version }}}}", config.repo_tag_prefix())];
    }
    crates
        .iter()
        .map(CrateConfig::tag_family_template)
        .collect()
}

/// The plan [`plan_next_version`] derives, and the skip line of each unit it
/// leaves untagged.
pub(crate) struct NextVersion {
    pub plan: Option<TagPlan>,
    pub skipped: Vec<String>,
}

pub(crate) fn plan_next_version(
    config_override: Option<&Path>,
    log: &StageLogger,
) -> Result<NextVersion> {
    let opts = TagOpts {
        config_override: config_override.map(Path::to_path_buf),
        ..Default::default()
    };
    let root = crate::commands::helpers::project_root_for(config_override)?;
    let config = load_config_at(&opts, &root)?;
    let workspace = load_workspace(&root)?;
    let mut cfg = ResolvedConfig::from_config(&config, &opts);
    let repo_shape = detect_repo_shape(&root, Some(&config), workspace.as_ref());

    // The remote decides which previous tags count, as it does for
    // `anodizer tag`: a tag deleted there for a re-cut can survive in this
    // clone and would plan the version after the one the remote will cut.
    let remote = super::push_remote(opts.push_remote.as_deref(), &root, &config, log, true);
    let remote_tags = git::RemoteTags::read(&root, &remote);
    if let Some(warning) = remote_tags.unreadable_warning() {
        log.verbose(&warning);
    }

    // A one-entry `crates:` repo tags in that crate's own family (see the
    // same adjustment in `tag::run`).
    if matches!(repo_shape, RepoShape::Single)
        && let [only] = config.crate_universe().as_slice()
    {
        cfg.tag_prefix = git::per_crate_tag_prefix(&only.name, &only.tag_family_template());
    }
    let mut sibling_prefixes: Vec<String> = Vec::new();
    if matches!(repo_shape, RepoShape::Lockstep) {
        let mut prefixes = lockstep_tag_prefixes(&config, &cfg.tag_prefix);
        if !prefixes.is_empty() {
            cfg.tag_prefix = prefixes.remove(0);
            sibling_prefixes = prefixes;
        }
    }

    let single = matches!(repo_shape, RepoShape::Single);
    let groups: Option<Vec<Vec<CrateConfig>>> = match repo_shape {
        RepoShape::PerCrate(groups) => Some(groups),
        RepoShape::FlatAggregate(crates) => Some(vec![crates]),
        RepoShape::Single | RepoShape::Lockstep => None,
    };

    if let Some(groups) = groups {
        let PerCrateTags {
            results, skipped, ..
        } = compute_per_crate_tags(
            &root,
            &groups,
            &opts,
            &cfg,
            config.git.as_ref(),
            Some(&config),
            &remote_tags,
            Spelling::Loop,
            log,
        )?;
        let planned: Vec<(git::SemVer, &str, &GroupTagResult)> = results
            .iter()
            .filter_map(|group| {
                let (tag, _) = group.new_tags.first()?;
                let semver = git::parse_semver_tag(tag).ok()?;
                Some((semver, tag.as_str(), group))
            })
            .collect();
        let crate_versions: HashMap<String, String> = planned
            .iter()
            .flat_map(|(semver, _, group)| {
                group
                    .crate_names
                    .iter()
                    .map(move |name| (name.clone(), semver.version_string()))
            })
            .collect();
        let newest = planned.iter().max_by(|a, b| a.0.cmp(&b.0));
        return Ok(NextVersion {
            plan: newest.map(|(semver, tag, group)| TagPlan {
                new_tag: tag.to_string(),
                new_version: semver.version_string(),
                old_tag: group.prev_tag.clone().unwrap_or_default(),
                crate_versions,
                chosen: group.chosen,
            }),
            skipped,
        });
    }

    // The single crate of a one-entry `crates:` list is read over its own
    // directory and manifest, as `tag` reads it; any other repository over
    // every commit and the shared version.
    let sole_crate = match config.crate_universe().as_slice() {
        [only] if single => load_crate_tag_info(&config, &only.name).map(|info| info.path),
        _ => None,
    };
    let shared = workspace
        .as_ref()
        .and_then(|ws| ws.workspace_package_version.clone());
    let (paths, manifest): (Vec<&str>, Option<String>) = match sole_crate.as_deref() {
        Some(path) => (vec![path], crate_manifest_version(&root, path).or(shared)),
        None => (
            Vec::new(),
            repo_level_manifest_version(&root, &config).or(shared),
        ),
    };
    let reads = TagReads {
        root: &root,
        git_config: config.git.as_ref(),
        remote: &remote_tags,
    };
    let unit = repo_unit(
        &root,
        cfg.clone(),
        reads,
        &paths,
        manifest,
        UnitScope::EveryCrate,
    )?;
    let prev_tag = unit.prev_tag;
    let Some(decision) = unit.decision else {
        return Ok(NextVersion {
            plan: None,
            skipped: vec![
                NoCut::NoChanges {
                    since: prev_tag.as_deref(),
                }
                .line(&cfg),
            ],
        });
    };
    let plan = planned_version(
        PlanInputs {
            cfg: &cfg,
            prev_tag: prev_tag.as_deref(),
            bump: decision.kind,
            cargo_current_ver: unit.manifest,
            version_override: None,
        },
        log,
    )?;
    // The plan `tag` would refuse is refused here too, before any tag exists.
    if let Some(plan) = plan.as_ref() {
        super::family_ahead::lockstep_tags_to_cut(
            &plan.new_tag,
            &plan.old_tag,
            &plan.new_version,
            &cfg,
            &sibling_prefixes,
            VersionFlag::Unset,
            TagReads {
                root: &root,
                git_config: config.git.as_ref(),
                remote: &remote_tags,
            },
            log,
        )?;
        // A plan makes no writeback, so a held-back warning prints here.
        for warning in super::family_ahead::take_local_only_at_head() {
            log.warn(&warning);
        }
    }
    let skipped = match plan {
        Some(_) => Vec::new(),
        None => vec![
            NoCut::NoBump {
                decision: &decision,
                prev_tag: prev_tag.as_deref(),
                version_flag: Some("--version"),
            }
            .line(&cfg),
        ],
    };
    // One version for the whole repository: every crate is written to it.
    Ok(NextVersion {
        plan: plan.map(|mut plan| {
            plan.crate_versions = config
                .crate_universe()
                .iter()
                .map(|c| (c.name.clone(), plan.new_version.clone()))
                .collect();
            plan
        }),
        skipped,
    })
}
