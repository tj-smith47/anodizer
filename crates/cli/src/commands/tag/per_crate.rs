use super::*;

/// The groups a per-crate run tags, and a skip line for each group it does not.
pub(crate) struct PerCrateTags {
    pub results: Vec<GroupTagResult>,
    /// `skipped tag for crate 'a' — <reason>`, one per group left untagged
    /// (`skipped tag — <reason>` under `--crate`).
    pub skipped: Vec<String>,
    /// The previous tag of the last group left untagged, which `--crate`
    /// prints as `new_tag=` and `old_tag=` when it cuts nothing.
    pub skipped_prev: Option<String>,
}

/// Compute tag results for all per-crate groups, performing change detection.
#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_per_crate_tags(
    workspace_root: &Path,
    groups: &[Vec<CrateConfig>],
    opts: &TagOpts,
    cfg: &ResolvedConfig,
    git_config: Option<&GitConfig>,
    preloaded_config: Option<&anodizer_core::config::Config>,
    remote_tags: &git::RemoteTags,
    spelling: Spelling<'_>,
    log: &StageLogger,
) -> Result<PerCrateTags> {
    let version_override = match spelling {
        Spelling::Crate { version_override } => version_override,
        Spelling::Loop => None,
    };
    // Use the already-loaded config when available to avoid a redundant disk
    // read; fall back to a fresh load, then to an empty default for fixture
    // repos that have no config file (e.g. integration-test temp dirs).
    let fallback: anodizer_core::config::Config;
    let anodizer_config: &anodizer_core::config::Config = if let Some(c) = preloaded_config {
        c
    } else {
        // A malformed explicitly-resolved config must fail, not silently
        // fall back to an empty default (the old `.ok().unwrap_or_default()`);
        // the default is reserved for fixture repos with genuinely no config.
        fallback = match resolve_config_path(opts) {
            Some(p) => crate::pipeline::load_config(&p)?,
            None => anodizer_core::config::Config::default(),
        };
        &fallback
    };

    // Change detection runs across ALL crates so depends_on propagation works.
    let changed = changed_crates(workspace_root, anodizer_config, remote_tags, log)?;
    let reads = TagReads {
        root: workspace_root,
        git_config,
        remote: remote_tags,
    };

    let mut results: Vec<GroupTagResult> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut skipped_prev: Option<String> = None;
    let line = |skip: &NoCut<'_>, group_cfg: &ResolvedConfig, names: &[&str]| match spelling {
        Spelling::Loop => skip.crate_line(group_cfg, names),
        Spelling::Crate { .. } => skip.line(group_cfg),
    };

    for group in groups {
        let names: Vec<&str> = group.iter().map(|c| c.name.as_str()).collect();
        let GroupWindow {
            cfg: group_cfg,
            prev_tag,
            manifest,
            decision,
        } = group_window(
            workspace_root,
            group,
            cfg,
            reads,
            &changed,
            version_override.is_some(),
        )?;
        let tag_prefix = group_cfg.tag_prefix.clone();
        let Some(decision) = decision else {
            let skip = NoCut::NoChanges {
                since: prev_tag.as_deref(),
            };
            skipped.push(line(&skip, &group_cfg, &names));
            skipped_prev = prev_tag;
            continue;
        };

        // The group's own manifest version drives the same Cargo-ahead model
        // the lockstep path applies, so a first tag starts from the crate's
        // real `[package].version`.
        let Some(plan) = planned_version(
            PlanInputs {
                cfg: &group_cfg,
                prev_tag: prev_tag.as_deref(),
                bump: decision.kind,
                cargo_current_ver: manifest,
                version_override: version_override.map(str::to_string),
            },
            log,
        )?
        else {
            // `--version` sets one group's version, so the loop names the
            // `--crate` spelling that takes it.
            let version_flag = match spelling {
                Spelling::Crate { .. } => "--version".to_string(),
                Spelling::Loop => format!("--crate {} --version", names[0]),
            };
            let skip = NoCut::NoBump {
                decision: &decision,
                prev_tag: prev_tag.as_deref(),
                version_flag: Some(&version_flag),
            };
            skipped.push(line(&skip, &group_cfg, &names));
            skipped_prev = prev_tag;
            continue;
        };
        let chosen = plan.chosen;
        let new_version = plan.new_version;
        let old_tag_str = plan.old_tag.as_str();

        log.verbose(&format!(
            "group {}: {} → {}{}",
            anodizer_core::text::bracketed(&names),
            old_tag_str,
            tag_prefix,
            new_version
        ));

        // A merged group plans one version from its first crate's family;
        // every other family it cuts must not already hold that version or
        // a higher one.
        let mut sibling_prefixes: Vec<String> = Vec::new();
        for crate_cfg in &group[1..] {
            let p = git::per_crate_tag_prefix(&crate_cfg.name, &crate_cfg.tag_family_template());
            if p != tag_prefix && !sibling_prefixes.contains(&p) {
                sibling_prefixes.push(p);
            }
        }
        super::family_ahead::lockstep_tags_to_cut(
            &format!("{tag_prefix}{new_version}"),
            old_tag_str,
            &new_version,
            &group_cfg,
            &sibling_prefixes,
            match spelling {
                Spelling::Loop => VersionFlag::Refused,
                Spelling::Crate {
                    version_override: Some(_),
                } => VersionFlag::Given,
                Spelling::Crate {
                    version_override: None,
                } => VersionFlag::Unset,
            },
            TagReads {
                root: workspace_root,
                git_config,
                remote: remote_tags,
            },
            log,
        )?;

        // Build per-crate tags and version updates.
        let mut new_tags: Vec<(String, String)> = Vec::new();
        let mut version_updates: Vec<(String, String)> = Vec::new();
        let mut crate_version_files: Vec<Vec<anodizer_core::config::VersionFileEntry>> = Vec::new();
        for crate_cfg in group {
            let crate_prefix =
                git::per_crate_tag_prefix(&crate_cfg.name, &crate_cfg.tag_family_template());
            let new_tag = format!("{}{}", crate_prefix, new_version);
            let message = format!("Release {}", new_tag);
            new_tags.push((new_tag, message));
            version_updates.push((crate_cfg.path.clone(), new_version.clone()));
            crate_version_files.push(resolve_version_files(
                Some(crate_cfg),
                Some(anodizer_config),
            ));
        }

        results.push(GroupTagResult {
            crate_names: group.iter().map(|c| c.name.clone()).collect(),
            new_tags,
            version_updates,
            old_version: git::version_from_tag(old_tag_str),
            prev_tag: (!old_tag_str.is_empty()).then(|| old_tag_str.to_string()),
            crate_version_files,
            chosen,
        });
    }

    Ok(PerCrateTags {
        results,
        skipped,
        skipped_prev,
    })
}
/// Template vars + process env every tag hook site provides: `Tag`,
/// `PrefixedTag`, `Version`, `PreviousTag` plus `ANODIZER_CURRENT_TAG` /
/// `ANODIZER_PREVIOUS_TAG`. One helper serves both the single/lockstep
/// `create_tag` closure and the per-crate group loop so the two sites
/// cannot drift. `ANODIZER_PREVIOUS_TAG` is REMOVED when there is no
/// previous tag: the per-crate loop reuses one process env across groups,
/// and a stale value left over from an earlier group would hand hooks a
/// wrong-crate tag range.
pub(crate) fn tag_hook_context(tag: &str, version: &str, prev: Option<&str>) -> TemplateVars {
    let mut tv = TemplateVars::new();
    tv.set("Tag", tag);
    tv.set("PrefixedTag", tag);
    tv.set("Version", version);
    if let Some(p) = prev {
        tv.set("PreviousTag", p);
    }
    // SAFETY: the tag subcommand runs single-threaded — no worker threads
    // exist here, so mutating the process env is safe. Hooks read these
    // via their subprocess environment.
    unsafe {
        std::env::set_var("ANODIZER_CURRENT_TAG", tag);
        match prev {
            Some(p) => std::env::set_var("ANODIZER_PREVIOUS_TAG", p),
            None => std::env::remove_var("ANODIZER_PREVIOUS_TAG"),
        }
    }
    tv
}

/// Run `tag_pre_hooks` / `tag_post_hooks` for one per-crate group, providing
/// the same template vars and process env as the single/lockstep `create_tag`
/// closure (via [`tag_hook_context`]). Runs once per UNIQUE tag: the group's
/// first tag stands in for the group (all its tags share one version), and
/// `fired` dedupes across groups — same-prefix groups bumping to the same
/// version resolve to ONE shared tag (mirroring the tag-creation dedup), so
/// its hooks must fire exactly once.
pub(crate) fn run_group_tag_hooks(
    hooks: &[anodizer_core::config::HookEntry],
    label: &str,
    key: &anodizer_core::config::HookListKey,
    group: &GroupTagResult,
    dry_run: bool,
    fired: &mut Vec<String>,
    log: &StageLogger,
) -> Result<()> {
    if hooks.is_empty() {
        return Ok(());
    }
    let Some((tag, _)) = group.new_tags.first() else {
        return Ok(());
    };
    if fired.iter().any(|t| t == tag) {
        return Ok(());
    }
    fired.push(tag.clone());
    // Version derives from the tag itself (family prefix stripped), matching
    // the single/lockstep closure's semantics; the group's version_updates
    // back-stop a tag with no extractable version.
    let version = git::version_from_tag(tag).unwrap_or_else(|| {
        group
            .version_updates
            .first()
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    });
    let tv = tag_hook_context(tag, &version, group.prev_tag.as_deref());
    run_hooks(
        hooks,
        label,
        key,
        HookRunContext::new(dry_run, log, Some(&tv)),
    )
}

/// The `[workspace.package].version` writes a per-crate run makes, one per
/// Cargo workspace whose inherited version a group's bump moves: every crate
/// inheriting that field takes the group's new version through it.
///
/// A group whose bump would also move an inheriting crate outside the group
/// is refused, since that crate would then carry a version no tag of its own
/// names. A bump to the version the workspace already holds writes nothing.
pub(crate) fn plan_workspace_version_bumps(
    workspace_root: &Path,
    config: Option<&anodizer_core::config::Config>,
    tag_results: &[GroupTagResult],
) -> Result<Vec<(PathBuf, String)>> {
    let mut bumps: Vec<(PathBuf, String)> = Vec::new();
    for r in tag_results {
        let group: Vec<&str> = r.crate_names.iter().map(String::as_str).collect();
        for (name, (path, version)) in r.crate_names.iter().zip(r.version_updates.iter()) {
            let crate_dir = workspace_root.join(path);
            let Some(inherited) = anodizer_core::config::inherited_package_version(&crate_dir)
            else {
                continue;
            };
            if &inherited == version {
                continue;
            }
            let siblings = config
                .map(|c| inheriting_crates_outside(c, workspace_root, &group, &crate_dir))
                .unwrap_or_default();
            if !siblings.is_empty() {
                refuse!(
                    "cannot tag crate '{name}' at {version}: {}",
                    anodizer_core::config::inherited_version_shared_conflict(
                        &anodizer_core::config::InheritedManifests::of(workspace_root, &crate_dir),
                        &inherited,
                        &siblings,
                        "list them in one `workspaces:` group",
                    )
                );
            }
            let root_manifest = anodizer_stage_build::version_sync::cargo_workspace_root_for(
                workspace_root,
                &crate_dir,
            )
            .join("Cargo.toml");
            if !bumps.iter().any(|(p, _)| p == &root_manifest) {
                bumps.push((root_manifest, version.clone()));
            }
        }
    }
    Ok(bumps)
}

pub(crate) fn run_per_crate_tag(
    dispatch: PerCrateDispatch,
    opts: &TagOpts,
    cfg: &ResolvedConfig,
    git_config: Option<&GitConfig>,
    anodizer_config: Option<&anodizer_core::config::Config>,
    controls: PushControls<'_>,
    log: &StageLogger,
) -> Result<()> {
    let PerCrateDispatch {
        groups,
        is_flat_aggregate,
        workspace_root,
        crate_flag,
    } = dispatch;
    let spelling = match &crate_flag {
        Some(version) => Spelling::Crate {
            version_override: version.as_deref(),
        },
        None => Spelling::Loop,
    };
    let cwd = workspace_root.clone();
    let PerCrateTags {
        results: tag_results,
        skipped,
        skipped_prev,
    } = compute_per_crate_tags(
        &workspace_root,
        &groups,
        opts,
        cfg,
        git_config,
        anodizer_config,
        controls.remote_tags,
        spelling,
        log,
    )?;
    if tag_results.is_empty() {
        match spelling {
            Spelling::Loop => {
                for line in &skipped {
                    log.status(line);
                }
                println!("anodizer-output crates=[]");
                println!("anodizer-output versions={{}}");
            }
            Spelling::Crate { .. } => {
                for line in &skipped {
                    log.status(line);
                }
                let prev = skipped_prev.as_deref().unwrap_or("");
                println!("new_tag={prev}");
                println!("old_tag={prev}");
                println!("part=none");
            }
        }
        return Ok(());
    }
    for line in &skipped {
        log.status(line);
    }
    if let (Spelling::Crate { .. }, Some(group)) = (spelling, tag_results.first())
        && group.crate_names.len() > 1
        && let Some(name) = opts.crate_name.as_deref()
    {
        log.status(&format!(
            "tagging '{name}' with its group ({}), which shares one version",
            group.crate_names.join(", ")
        ));
    }
    super::family_ahead::refuse_an_unpushed_tag(
        &workspace_root,
        controls.remote_tags,
        controls.remote,
        tag_results
            .iter()
            .flat_map(|r| r.new_tags.iter().map(|(tag, _)| tag.as_str())),
        opts.dry_run,
        log,
    )?;

    let all_tagged_crates: Vec<String> = tag_results
        .iter()
        .flat_map(|r| r.crate_names.iter().cloned())
        .collect();

    let all_version_updates: Vec<(String, String)> = tag_results
        .iter()
        .flat_map(|r| r.version_updates.iter().cloned())
        .collect();

    // Dedupe across groups: same-prefix crates bumping to the same version
    // resolve to ONE shared tag, which must be created and pushed exactly once.
    let mut all_new_tags: Vec<String> = Vec::new();
    for r in &tag_results {
        for (t, _) in &r.new_tags {
            if !all_new_tags.contains(t) {
                all_new_tags.push(t.clone());
            }
        }
    }

    // Refused in a dry run too, before any tag exists.
    let workspace_version_bumps =
        plan_workspace_version_bumps(&workspace_root, anodizer_config, &tag_results)?;

    // Conflict-check + dedupe the version_files rewrites BEFORE the
    // dry-run/real split so a conflicting config bails identically in both
    // modes (and before any manifest is touched in the real run).
    let vf_plan = plan_version_files_rewrites(&tag_results)?;

    // One changelog target per bumped crate across all groups, each rendered
    // from its OWN group's previous tag to ITS new version. Empty when the
    // refresh is disabled.
    controls.changelog.warn(log);
    let mut changelog_targets = if controls.changelog.enabled {
        plan_changelog_targets(&cwd, &tag_results)
    } else {
        Vec::new()
    };
    // The real packaged crates behind the targets, captured BEFORE the flat-
    // aggregate collapse below replaces them with one synthetic project-label
    // target — provenance markers must name publishable crates only.
    let marker_crates: Vec<(String, PathBuf, String)> = changelog_targets
        .iter()
        .map(|t| {
            (
                t.crate_name.clone(),
                t.crate_dir.clone(),
                t.to_version.clone(),
            )
        })
        .collect();
    // Per-crate(multi-track) targets already carry distinct correct tags, so a
    // single routed call covers both destinations (no aggregate split needed).
    let cl_config = changelog_config_for(anodizer_config);
    let mut changelog_routing = ChangelogRouting::from_config(&cl_config);

    // Collapse the per-crate targets to ONE flat aggregate when this group is a
    // `FlatAggregate` (a flat `crates:` list whose members share one tag track,
    // bumped to N identically-prefixed tags) routed to one shared root: it is a
    // single lockstep release, not N multi-track subsections. Promoting each
    // member's section under the same `## [v<X.Y.Z>]` heading would strand every
    // member after the first and graft spurious `### <crate>` subsections — the
    // same bug the `changelog` command collapses. Genuine multi-track
    // (`PerCrate`) or per-crate files keep their per-crate targets.
    if collapse_targets_to_flat_aggregate(
        &mut changelog_targets,
        &cwd,
        anodizer_config,
        is_flat_aggregate && changelog_routing.root_enabled && !changelog_routing.per_crate,
    ) {
        changelog_routing.single_track = true;
    }

    // Genuine multi-track root: each target owns a `### <crate>` subsection.
    // Multi-track-ness is a property of the repo TOPOLOGY — more than one crate
    // routed to the shared root, whatever the number of tracks bumped this run. A
    // PerCrate release bumps one crate per tag, yet that crate's section still
    // belongs in the shared root as a tag-prefixed `## [<tag>]` section promoted
    // from its `### <crate>` subsection; gating on the per-run bump count would
    // drop every single-crate release to the flat roll (bare `## [<version>]`
    // headings that collide across tracks). Gate on the full root-routed crate
    // count from the one shared `config_root_crate_names` source — also the
    // crate-name set the renderer uses to bootstrap and classify subsections —
    // so this matches the refresh path and the two cannot diverge.
    changelog_routing.root_crate_names = anodizer_config
        .map(|cfg| {
            crate::commands::changelog_sync::config_root_crate_names(
                cfg,
                changelog_routing.root_crates,
            )
        })
        .unwrap_or_default();
    changelog_routing.multitrack = changelog_routing.root_enabled
        && !changelog_routing.single_track
        && changelog_routing.root_crate_names.len() > 1;

    // Build crate-name → new-version map from version_updates (path → version),
    // joined against crate_names so the output uses canonical crate names rather
    // than filesystem paths. Each group's crates share the same new version.
    // BTreeMap so the emitted JSON key order is stable across runs — CI logs
    // and doc examples must not flicker on HashMap iteration order.
    let versions_map: std::collections::BTreeMap<String, String> = tag_results
        .iter()
        .flat_map(|r| {
            r.crate_names
                .iter()
                .zip(r.version_updates.iter())
                .map(|(name, (_, ver))| (name.clone(), ver.clone()))
        })
        .collect();

    // One heal per distinct Cargo workspace behind this run's crates, on the
    // same scoping `sync_workspace_deps` applies: an independent sibling
    // workspace keeps its own cadence and is never rewritten from here.
    let heal_scopes: std::collections::BTreeSet<PathBuf> = all_version_updates
        .iter()
        .map(|(path, _)| {
            anodizer_stage_build::version_sync::cargo_workspace_root_for(
                &workspace_root,
                &workspace_root.join(path),
            )
        })
        .collect();

    // The plan pass runs the same writes: while `git::planning()` holds,
    // every write records its file and writes nothing.
    let write = |log: &StageLogger| -> Result<bool> {
        // The shared field first, so `sync_version` finds each inheriting
        // crate already at its new version and leaves its manifest as written.
        for (root_manifest, version) in &workspace_version_bumps {
            crate::commands::bump::cargo_edit::rewrite_workspace_package_version(
                root_manifest,
                version,
            )?;
            log.status(&format!(
                "set [workspace.package].version → {version} in {}",
                anodizer_core::path_util::display_in_project(&workspace_root, root_manifest)
            ));
        }
        // Apply version bumps across all changed crates in a single commit.
        // Crate paths are repo-root-relative; resolve each against the
        // discovered workspace root so the manifest IO matches the git working
        // dir even when `tag` runs from a subdirectory.
        for (path, new_version) in &all_version_updates {
            anodizer_stage_build::version_sync::sync_version(
                &workspace_root,
                path,
                new_version,
                false,
                log,
            )?;
        }

        // Propagate every bumped crate's new version into sibling manifests'
        // intra-workspace `[dependencies].<crate>.version` requirements. Without this,
        // a workspace member that depends on a sibling at the old required
        // version (e.g. `cfgd-core = { path = "../cfgd-core", version = "0.3.5" }`)
        // still references the pre-bump version after sync_version() rewrites
        // only `[package].version`, and `cargo publish` later fails with
        // "failed to select a version for the requirement <sibling> = ^<old>".
        //
        // Each propagation is scoped to the Cargo workspace that owns the
        // bumped crate, so a bump in one release group never rewrites a version requirement in
        // an independent group whose crates live in a separate Cargo workspace.
        let mut intra_ws_modified: Vec<String> = Vec::new();
        for group_result in &tag_results {
            for (crate_name, (crate_path, new_version)) in group_result
                .crate_names
                .iter()
                .zip(group_result.version_updates.iter())
            {
                let abs_crate_dir = workspace_root.join(crate_path);
                let modified = anodizer_stage_build::version_sync::sync_workspace_deps(
                    &workspace_root,
                    &abs_crate_dir,
                    crate_name,
                    new_version,
                    false,
                    log,
                )?;
                for path in modified {
                    intra_ws_modified.push(anodizer_core::path_util::display_under_root(
                        &workspace_root,
                        Path::new(&path),
                    ));
                }
            }
        }

        // Raise every remaining stale internal minimum — including on crates no
        // group released this run — so a bump commit stranded off the default
        // branch cannot leave the next publish resolving an old sibling.
        for scope in &heal_scopes {
            for healed in heal_dep_minimums(
                scope,
                Propagated::TopLevelSections(&versions_map),
                false,
                log,
            )? {
                intra_ws_modified.push(anodizer_core::path_util::display_under_root(
                    &workspace_root,
                    &healed,
                ));
            }
        }

        // Update each Cargo.lock the bumped manifests resolve to: one per Cargo
        // workspace, and its own for a crate that belongs to none.
        let mut lock_dirs: Vec<std::path::PathBuf> = all_version_updates
            .iter()
            .filter_map(|(path, _)| {
                anodizer_core::config::cargo_lock_root(&workspace_root.join(path))
            })
            .collect();
        lock_dirs.sort();
        lock_dirs.dedup();
        let mut lockfiles: Vec<String> = Vec::new();
        for dir in &lock_dirs {
            lockfiles.extend(super::refresh_cargo_lock(
                workspace_root.as_path(),
                dir,
                log,
            )?);
        }

        // Stage all bumped Cargo.toml files + intra-workspace dep rewrites +
        // Cargo.lock.
        let mut files_to_stage: Vec<String> = all_version_updates
            .iter()
            .map(|(path, _)| format!("{}/Cargo.toml", path))
            .collect();
        for (root_manifest, _) in &workspace_version_bumps {
            intra_ws_modified.push(anodizer_core::path_util::display_under_root(
                &workspace_root,
                root_manifest,
            ));
        }
        for rel in &intra_ws_modified {
            if !files_to_stage.contains(rel) {
                files_to_stage.push(rel.clone());
            }
        }
        // Rewrite enrolled version_files using each crate's group old→new.
        // The plan is conflict-checked (a shared path with non-identical
        // (old,new) pairs bails) and deduped once, identically to the dry-run
        // branch, so the preview matches the real run.
        let vf_changed = rewrite_and_stage_version_files(&workspace_root, &vf_plan, false, log)?;
        for f in vf_changed {
            if !files_to_stage.contains(&f) {
                files_to_stage.push(f);
            }
        }

        // Refresh each bumped crate's CHANGELOG.md and fold the written
        // (repo-relative) paths into the same bump commit.
        let cl_changed =
            render_and_stage_changelogs(&cwd, &changelog_targets, &changelog_routing, false, log)?;
        for f in &cl_changed {
            if !files_to_stage.contains(f) {
                files_to_stage.push(f.clone());
            }
        }

        for lockfile in lockfiles {
            if !files_to_stage.contains(&lockfile) {
                files_to_stage.push(lockfile);
            }
        }
        let staged_refs: Vec<&str> = files_to_stage.iter().map(|s| s.as_str()).collect();

        // Each crate's new version is in the subject (core → 1.1.0, cli →
        // 2.1.0): one version may be correct for only one group.
        let bump_summary = git::release_bump_summary(
            tag_results
                .iter()
                .flat_map(|r| r.crate_names.iter().zip(r.version_updates.iter()))
                .map(|(name, (_, ver))| (name.as_str(), ver.as_str())),
        );
        let bump_summary = if bump_summary.is_empty() {
            all_tagged_crates.join(", ")
        } else {
            bump_summary
        };
        // Markers derived from the actually-written paths per REAL crate: a
        // crate earns one only when its own crate-root CHANGELOG.md was
        // regenerated, so a shared-root-only write never vouches for member
        // files the tool did not touch, and one crate's regeneration never
        // vouches for a same-numbered version of a sibling.
        let cl_markers = crate::commands::changelog_sync::changelog_provenance_markers(
            &cwd,
            &marker_crates,
            &cl_changed,
        );
        git::stage_and_commit_in(
            &workspace_root,
            &staged_refs,
            &crate::commands::changelog_sync::commit_message_with_markers(
                git::release_bump_subject(&bump_summary, skip_ci_suffix(cfg.skip_ci_on_bump)),
                &cl_markers,
            ),
            false,
            log,
        )
    };
    super::refuse_writes_over_edits(&workspace_root, opts.dry_run, false, log, &write)?;
    if !opts.dry_run {
        super::guard_the_writeback(&workspace_root, || write(log))?;

        // Pre hooks run once per unique tag, after the bump commit and before
        // the group's tags exist — the same point in the lifecycle at which
        // the single/lockstep closure runs them.
        let mut pre_fired: Vec<String> = Vec::new();
        for group_result in &tag_results {
            run_group_tag_hooks(
                controls.pre_hooks,
                "tag-pre",
                &anodizer_core::config::HookListKey::new("tag.tag_pre_hooks"),
                group_result,
                false,
                &mut pre_fired,
                log,
            )?;
        }

        // Create all tags locally; push happens atomically below. Crates that
        // share one tag prefix AND bump to the same version resolve to the SAME
        // tag (a lockstep aggregate expressed as a flat `crates:` list); creating
        // it once per crate would fail the second with "tag already exists", so
        // dedupe to one creation per distinct tag.
        let mut created: Vec<&str> = Vec::new();
        for group_result in &tag_results {
            for (tag, message) in &group_result.new_tags {
                if created.contains(&tag.as_str()) {
                    continue;
                }
                git::create_tag_local_only(
                    &cwd,
                    tag,
                    message,
                    controls.remote,
                    false,
                    controls.sign,
                    log,
                )?;
                created.push(tag.as_str());
            }
        }
    } else {
        // Dry-run: preview the same conflict-checked, deduped rewrite plan
        // without touching disk.
        for (root_manifest, version) in &workspace_version_bumps {
            log.status(&format!(
                "(dry-run) would set [workspace.package].version → {version} in {}",
                anodizer_core::path_util::display_in_project(&workspace_root, root_manifest)
            ));
        }
        rewrite_and_stage_version_files(&workspace_root, &vf_plan, true, log)?;
        render_and_stage_changelogs(&cwd, &changelog_targets, &changelog_routing, true, log)?;
        // Preview exactly the heals the real run will make: every crate this
        // run releases resolves to its new version, and the top-level minimums
        // `sync_workspace_deps` owns are left to it in both modes.
        for scope in &heal_scopes {
            heal_dep_minimums(
                scope,
                Propagated::TopLevelSections(&versions_map),
                true,
                log,
            )?;
        }
        // Dry-run previews the pre hooks too, matching the single/lockstep
        // closure (which invokes run_hooks in dry mode).
        let mut pre_fired: Vec<String> = Vec::new();
        for group_result in &tag_results {
            run_group_tag_hooks(
                controls.pre_hooks,
                "tag-pre",
                &anodizer_core::config::HookListKey::new("tag.tag_pre_hooks"),
                group_result,
                true,
                &mut pre_fired,
                log,
            )?;
        }
        // Preview the tag creations too, one line per distinct tag, matching
        // the single/lockstep closure. Routing through create_tag_local_only in
        // dry-run mode reuses its exact `(dry-run) would create local [signed]
        // tag …` wording and honors the resolved sign flag; it creates nothing.
        let mut previewed: Vec<&str> = Vec::new();
        for group_result in &tag_results {
            for (tag, message) in &group_result.new_tags {
                if previewed.contains(&tag.as_str()) {
                    continue;
                }
                git::create_tag_local_only(
                    &cwd,
                    tag,
                    message,
                    controls.remote,
                    true,
                    controls.sign,
                    log,
                )?;
                previewed.push(tag.as_str());
            }
        }
    }

    // Build the structured-output payloads up front, but DON'T print them
    // yet: a downstream consumer treats `anodizer-output crates=…` as "these
    // crates are tagged and pushed". Emitting before the atomic push would
    // advertise a successful tagging even when the push then fails (the `?`
    // below aborts mid-command, leaving the consumer believing the tags
    // published). Defer the `println!`s until after the push returns Ok.
    let crates_json =
        serde_json::to_string(&all_tagged_crates).unwrap_or_else(|_| "[]".to_string());

    let versions_json = serde_json::to_string(&versions_map).unwrap_or_else(|_| "{}".to_string());

    // Per-crate auto-dispatch shares the fully-local default: a bare run pushes
    // nothing. `--push` / `tag.push=true` opts into the atomic branch+tags push;
    // `--push-tags-only` opts into the deferred-branch pattern (push the tags
    // now, advance the branch after publish succeeds); `--push-dry-run` previews
    // the atomic push without executing it. Pushing tags without their bump
    // commit (an orphan tag) is reachable only through explicit `--push-tags-only`.
    let push_dry = opts.dry_run || opts.push_dry_run;
    let push_branch = if opts.push_tags_only {
        None
    } else if resolve_effective_push(opts, controls.config_push) || opts.push_dry_run {
        // `--push-dry-run` selects the atomic branch+tags push even without
        // `--push`, mirroring the single/lockstep path; the push leg below then
        // runs in preview mode via `push_dry`.
        Some(git::get_current_branch_in(&workspace_root)?)
    } else {
        None
    };
    if push_branch.is_some() || opts.push_tags_only {
        git::push_branch_and_tags_atomic_in(
            &cwd,
            &git::AtomicPushSpec {
                remote: controls.remote,
                branch: push_branch.as_deref(),
                tags: &all_new_tags,
                dry_run: push_dry,
                strict: opts.strict,
            },
            log,
        )?;
    } else if !opts.dry_run {
        log.status(&format!(
            "created {} locally; nothing was pushed — \
             pass --push to push the bump commit + tags atomically",
            all_new_tags.join(", ")
        ));
    }

    // Push succeeded (or was a dry-run/preview no-op that returns Ok). Now it
    // is safe to advertise the tagged crates + versions — and it must happen
    // BEFORE the post hooks: the tags are live on the remote at this point, so
    // a failing post hook must not abort the command with the payload
    // unprinted (a CI consumer would read the missing payload as "nothing
    // tagged" while live tags exist). In dry-run the lines still appear so CI
    // can observe what would be tagged.
    match (spelling, tag_results.first()) {
        (Spelling::Crate { .. }, Some(group)) => {
            println!("new_tag={}", all_new_tags[0]);
            println!("old_tag={}", group.prev_tag.as_deref().unwrap_or(""));
            println!("part={}", group.chosen.part());
        }
        _ => {
            println!("anodizer-output crates={}", crates_json);
            println!("anodizer-output versions={}", versions_json);
        }
    }

    // Post hooks run only after the push succeeded, mirroring the closure's
    // post-push placement (a failed push must not fire release-announce-style
    // post hooks). A post-hook failure still errors the command.
    let mut post_fired: Vec<String> = Vec::new();
    for group_result in &tag_results {
        run_group_tag_hooks(
            controls.post_hooks,
            "tag-post",
            &anodizer_core::config::HookListKey::new("tag.tag_post_hooks"),
            group_result,
            opts.dry_run,
            &mut post_fired,
            log,
        )?;
    }

    Ok(())
}
