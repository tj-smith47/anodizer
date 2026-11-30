use super::*;

/// Resolve the effective `changelog:` block (owned), falling back to the
/// default (root-only) when no config or no `changelog:` block is present, so
/// the routing decision is uniform across every tagging mode.
pub(crate) fn changelog_config_for(
    config: Option<&anodizer_core::config::Config>,
) -> anodizer_core::config::ChangelogConfig {
    config.and_then(|c| c.changelog.clone()).unwrap_or_default()
}

pub(crate) fn apply_workspace_bump(
    workspace_root: &Path,
    ws: &WorkspaceInfo,
    new_version: &str,
    edits: &WorkspaceBumpEdits<'_>,
    dry_run: bool,
    skip_ci_on_bump: bool,
    log: &StageLogger,
) -> Result<bool> {
    let WorkspaceBumpEdits { vf, cl } = edits;
    // Only the members that take `[workspace.package].version` move with it;
    // a member writing a version of its own keeps it.
    let members: Vec<&crate::commands::bump::cargo_edit::MemberInfo> = ws
        .members
        .iter()
        .filter(|m| m.inherits_workspace_version)
        .collect();
    let rows: Vec<PlanRow> = members
        .iter()
        .map(|m| {
            let current = member_version(m, ws).unwrap_or_default();
            let level = if current == new_version {
                BumpLevel::Skip
            } else {
                BumpLevel::Explicit
            };
            PlanRow {
                crate_name: m.name.clone(),
                current,
                next: new_version.to_string(),
                level,
                reason: "workspace tag".into(),
                edited_files: vec![],
                manifest: m.manifest_path.clone(),
                inherits_workspace_version: m.inherits_workspace_version,
            }
        })
        .collect();

    // A manifest already at the new version (a manual bump) still gets its
    // changelog section, in a commit of its own; its manifests and version
    // files were moved by hand.
    let moves = rows.iter().any(|r| r.level != BumpLevel::Skip);
    if !moves {
        log.verbose(&format!(
            "workspace already at {}, nothing to sync",
            new_version
        ));
        if !cl.enabled {
            return Ok(false);
        }
    }

    // Lockstep splits the changelog destinations: per-crate files get one target
    // per member, but the shared root gets a SINGLE aggregate target. The members
    // all share the one workspace tag, so promoting per-member into the root would
    // strand every member after the first (the `## [tag]` heading already exists).
    // The aggregate target spans the whole workspace (`crate_dir = workspace_root`,
    // unfiltered) so the root section aggregates the entire release.
    let per_crate_targets: Vec<ChangelogTarget> = if cl.enabled && cl.routing.per_crate {
        members
            .iter()
            .map(|m| ChangelogTarget {
                crate_name: m.name.clone(),
                crate_dir: m
                    .manifest_path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| workspace_root.to_path_buf()),
                from_tag: cl.from_tag.map(str::to_string),
                to_version: new_version.to_string(),
                full_tag: cl.full_tag.to_string(),
            })
            .collect()
    } else {
        Vec::new()
    };
    let per_crate_routing = ChangelogRouting {
        root_enabled: false,
        per_crate: true,
        chronology: cl.routing.chronology,
        root_crates: cl.routing.root_crates,
        single_track: false,
        // Per-crate files are flat and independent; the root is handled by the
        // separate aggregate routing below.
        multitrack: false,
        root_crate_names: Vec::new(),
    };

    let root_aggregate_target: Vec<ChangelogTarget> = if cl.enabled && cl.routing.root_enabled {
        vec![ChangelogTarget {
            crate_name: members.first().map(|m| m.name.clone()).unwrap_or_default(),
            crate_dir: workspace_root.to_path_buf(),
            from_tag: cl.from_tag.map(str::to_string),
            to_version: new_version.to_string(),
            full_tag: cl.full_tag.to_string(),
        }]
    } else {
        Vec::new()
    };
    let root_routing = ChangelogRouting {
        root_enabled: true,
        per_crate: false,
        chronology: cl.routing.chronology,
        // The lockstep aggregate is one flat whole-release section (not a
        // per-crate `### subsection`), so the per-crate `root.crates` filter
        // must not gate it; filtering on the arbitrary first-member name would
        // silently drop the entire lockstep root changelog.
        root_crates: None,
        // One shared workspace tag over all members: the root holds one flat
        // whole-release block. Force the flat roll so a curated `[Unreleased]`
        // whose `### <Heading>` titles diverge from the configured `groups:`
        // is not misread as multi-track and grafted with a `### <crate>`.
        single_track: true,
        // A lockstep aggregate is flat, never multitrack.
        multitrack: false,
        root_crate_names: Vec::new(),
    };

    // The plan pass runs the same writes: while `git::planning()` holds,
    // every write records its file and writes nothing.
    let write = |log: &StageLogger| -> Result<bool> {
        // `apply_plan` heals every minimum in this workspace as the last step of its
        // dep-spec propagation, so the real path needs no separate sweep.
        let mut staged_rel: Vec<String> = Vec::new();
        if moves {
            apply_plan(workspace_root, &rows, false, log)?;
            let lockfile = super::refresh_cargo_lock(workspace_root, workspace_root, log)?;
            let root_manifest = ws.root.join("Cargo.toml");
            let mut staged: Vec<PathBuf> = vec![root_manifest.clone()];
            for m in &members {
                if m.manifest_path != root_manifest && !staged.contains(&m.manifest_path) {
                    staged.push(m.manifest_path.clone());
                }
            }
            staged_rel.extend(
                staged
                    .iter()
                    .map(|p| anodizer_core::path_util::display_under_root(workspace_root, p)),
            );
            staged_rel.extend(lockfile);
        }

        // version_files are repo-root-relative already; rewrite the shared old→new
        // and fold the changed paths into the same bump commit.
        if let Some(old) = vf.old.filter(|_| moves) {
            let plan = shared_version_files_plan(vf.units, old, new_version)?;
            let vf_changed = rewrite_and_stage_version_files(workspace_root, &plan, false, log)?;
            for f in vf_changed {
                if !staged_rel.contains(&f) {
                    staged_rel.push(f);
                }
            }
        }

        // Refresh the per-crate files (one section per member) and the single
        // aggregate root section, folding every written (repo-relative) path into
        // the same bump commit.
        let mut cl_changed = render_and_stage_changelogs(
            workspace_root,
            &per_crate_targets,
            &per_crate_routing,
            false,
            log,
        )?;
        cl_changed.extend(render_and_stage_changelogs(
            workspace_root,
            &root_aggregate_target,
            &root_routing,
            false,
            log,
        )?);
        for f in &cl_changed {
            if !staged_rel.contains(f) {
                staged_rel.push(f.clone());
            }
        }

        let staged_refs: Vec<&str> = staged_rel.iter().map(|s| s.as_str()).collect();

        // Provenance markers derived from the actually-written paths across ALL
        // members (not just the per-crate targets): a root-only aggregate config
        // regenerates no member's own CHANGELOG.md and creates no marker, while a
        // member whose directory is the workspace root owns the root file and
        // does.
        let marker_crates: Vec<(String, PathBuf, String)> = members
            .iter()
            .map(|m| {
                (
                    m.name.clone(),
                    m.manifest_path
                        .parent()
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| workspace_root.to_path_buf()),
                    new_version.to_string(),
                )
            })
            .collect();
        let cl_markers = crate::commands::changelog_sync::changelog_provenance_markers(
            workspace_root,
            &marker_crates,
            &cl_changed,
        );
        git::stage_and_commit_in(
            workspace_root,
            &staged_refs,
            &crate::commands::changelog_sync::commit_message_with_markers(
                git::release_bump_subject(
                    &git::release_bump_summary([("workspace", new_version)]),
                    skip_ci_suffix(skip_ci_on_bump),
                ),
                &cl_markers,
            ),
            false,
            log,
        )
    };
    super::refuse_writes_over_edits(workspace_root, dry_run, false, log, &write)?;
    let moved = format!(
        "{} → {new_version}",
        anodizer_core::text::count_noun(
            rows.iter().filter(|r| r.level != BumpLevel::Skip).count(),
            "workspace crate",
            "workspace crates"
        )
    );
    if dry_run {
        if moves {
            log.status(&format!("(dry-run) would bump {moved}"));
        }
        if let Some(old) = vf.old.filter(|_| moves) {
            let plan = shared_version_files_plan(vf.units, old, new_version)?;
            rewrite_and_stage_version_files(workspace_root, &plan, true, log)?;
        }
        render_and_stage_changelogs(
            workspace_root,
            &per_crate_targets,
            &per_crate_routing,
            true,
            log,
        )?;
        render_and_stage_changelogs(
            workspace_root,
            &root_aggregate_target,
            &root_routing,
            true,
            log,
        )?;
        // Preview exactly the heals the real run will make: every member
        // resolves to the version this bump writes, and the minimums
        // `apply_plan`'s propagation owns are left to it in both modes.
        let bumped: std::collections::BTreeMap<String, String> = rows
            .iter()
            .filter(|r| r.level != BumpLevel::Skip)
            .map(|r| (r.crate_name.clone(), r.next.clone()))
            .collect();
        heal_dep_minimums(workspace_root, Propagated::EveryTable(&bumped), true, log)?;
        return Ok(false);
    }

    let committed = super::guard_the_writeback(workspace_root, || write(log))?;
    if moves {
        log.status(&format!("bumped {moved}"));
    }
    Ok(committed)
}

/// Refuse a run over crates whose Cargo layout cargo refuses, before anything
/// is written.
///
/// cargo is asked for each crate's workspace
/// ([`anodizer_core::config::check_cargo_layout`]); a layout it refuses (a
/// package an ancestor `[workspace]` neither lists nor excludes, a
/// `package.workspace` naming no workspace, a member manifest that does not
/// load) would leave a version writeback beside a lockfile cargo cannot
/// refresh, so the run stops naming the crate, then cargo's own message.
pub(crate) fn refuse_a_layout_cargo_refuses<'a>(
    root: &Path,
    crates: impl IntoIterator<Item = &'a CrateConfig>,
    verb: &str,
) -> Result<()> {
    for c in crates {
        anodizer_core::config::check_cargo_layout(&root.join(&c.path))
            .with_context(|| format!("cannot {verb} crate '{}'", c.name))
            .map_err(anodizer_core::error_class::deterministic)?;
    }
    Ok(())
}

/// Refuse a config whose crates take `[workspace.package].version` from a
/// Cargo workspace above the directory the command rewrites.
///
/// The shared field lives in a manifest the version writeback never opens,
/// so a tag cut from here names a version cargo does not build. The release
/// refuses such a tag with the same message (`version_sync`), so the tag is
/// refused before anything is written.
pub(crate) fn refuse_a_workspace_version_above_the_root(
    root: &Path,
    config: Option<&Config>,
    workspace: Option<&WorkspaceInfo>,
    verb: &str,
) -> Result<()> {
    // The refused cases are a config directory that is itself a package
    // inheriting from a workspace above it, and a workspace whose root lies
    // outside the git checkout, whose manifest the bump commit cannot hold.
    // A config directory holding no manifest of its own, below a workspace
    // root inside the checkout, releases that workspace and bumps its shared
    // version.
    let canonical_root =
        anodizer_core::path_util::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let nearest_manifest = anodizer_core::config::cargo_manifest_dir(&canonical_root);
    let checkout = anodizer_core::config::checkout_root(&canonical_root);
    // `ws.root` keeps the caller's spelling, which differs from the canonical
    // one wherever a symlink sits above it (macOS's /var -> /private/var).
    if workspace.is_some_and(|ws| {
        let ws_root =
            anodizer_core::path_util::canonicalize(&ws.root).unwrap_or_else(|_| ws.root.clone());
        ws.workspace_package_version.is_some()
            && ws_root.starts_with(&checkout)
            && (ws_root.starts_with(&canonical_root)
                || nearest_manifest.as_deref() == Some(ws_root.as_path()))
    }) {
        return Ok(());
    }
    let Some(config) = config else {
        return Ok(());
    };
    for crate_cfg in config.crate_universe() {
        let crate_dir = root.join(&crate_cfg.path);
        if let Some(inherited) = anodizer_core::config::inherited_package_version(&crate_dir) {
            refuse!(
                "cannot {verb} crate '{}': {}",
                crate_cfg.name,
                anodizer_core::config::inherited_version_conflict(
                    &anodizer_core::config::InheritedManifests::of(root, &crate_dir),
                    &inherited
                )
            );
        }
    }
    Ok(())
}
