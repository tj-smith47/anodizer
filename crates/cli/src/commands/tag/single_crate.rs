use super::*;

/// The warning a single crate's `tag` prints when `version_sync` is off and
/// the config still names files the bump commit would carry: the enrolled
/// version files and the changelog are left as they are, since that commit
/// is made only under `version_sync`. `None` when nothing is left.
pub(crate) fn version_sync_off_warning(
    owner: &str,
    version_files: &[anodizer_core::config::VersionFileEntry],
    changelog: bool,
) -> Option<String> {
    let mut left: Vec<String> = version_files.iter().map(|f| f.path().to_string()).collect();
    left.dedup();
    if changelog {
        left.push("the changelog".to_string());
    }
    if left.is_empty() {
        return None;
    }
    Some(format!(
        "version_sync is off for '{owner}', so the tag leaves {} as {} and makes no bump commit; \
         set version_sync.enabled: true on the crate to rewrite {} in the bump commit",
        anodizer_core::text::and_joined(&left),
        if left.len() == 1 { "it is" } else { "they are" },
        if left.len() == 1 { "it" } else { "them" },
    ))
}

/// Bring one configured crate's manifests to `new_version`: rewrite its own
/// `[package].version`, propagate that version into sibling `path + version`
/// dep minimums, and heal every remaining stale minimum in the Cargo workspace
/// that owns it.
///
/// `crate_path` is the config-declared, repo-root-relative crate directory;
/// it is resolved against `workspace_root` so the manifest IO hits the tree
/// git operates on even when `tag` runs from a subdirectory. Returns the
/// crate's package name (`None` when its manifest is unreadable) and the
/// manifests the dep edits touched, for staging into the bump commit.
pub(crate) fn sync_single_crate_manifests(
    workspace_root: &Path,
    crate_path: &str,
    new_version: &str,
    dry_run: bool,
    log: &StageLogger,
) -> Result<(Option<String>, Vec<String>)> {
    let abs_crate_dir = workspace_root.join(crate_path);
    anodizer_stage_build::version_sync::sync_version(
        workspace_root,
        crate_path,
        new_version,
        dry_run,
        log,
    )?;

    // An unreadable or malformed manifest is an error: the crate's own version
    // was just rewritten, so skipping the sibling dep-spec update would leave
    // siblings requiring the version before it.
    let crate_name = crate::commands::bump::cargo_edit::parse_member_manifest(
        &abs_crate_dir.join("Cargo.toml"),
    )?
    .map(|m| m.name);

    // Update dependency version specs in other crates that belong to the SAME
    // Cargo workspace as the bumped crate. Scoping to the owning workspace
    // prevents this bump from rewriting a path-dep version in an independent
    // release group on a different cadence.
    let mut dep_modified: Vec<String> = match crate_name {
        Some(ref name) => anodizer_stage_build::version_sync::sync_workspace_deps(
            workspace_root,
            &abs_crate_dir,
            name,
            new_version,
            dry_run,
            log,
        )?
        .iter()
        .map(|p| anodizer_core::path_util::display_under_root(workspace_root, Path::new(p)))
        .collect(),
        None => Vec::new(),
    };

    // Raise every remaining stale internal minimum in the owning workspace,
    // including minimums on siblings this run does not release: a bump commit
    // stranded off the default branch otherwise leaves the branch resolving an
    // old sibling at the next publish.
    let heal_scope = anodizer_stage_build::version_sync::cargo_workspace_root_for(
        workspace_root,
        &abs_crate_dir,
    );
    // Under `--dry-run` the manifest still holds the old version, so the map is
    // what makes the preview resolve this crate to the version the real run
    // writes; the minimums `sync_workspace_deps` owns are left to it in both modes.
    let pending: std::collections::BTreeMap<String, String> = crate_name
        .iter()
        .map(|name| (name.clone(), new_version.to_string()))
        .collect();
    for healed in heal_dep_minimums(
        &heal_scope,
        Propagated::TopLevelSections(&pending),
        dry_run,
        log,
    )? {
        let path = anodizer_core::path_util::display_under_root(workspace_root, &healed);
        if !dep_modified.contains(&path) {
            dep_modified.push(path);
        }
    }

    Ok((crate_name, dep_modified))
}

/// One crate's changelog render inside a bump commit.
pub(crate) struct OneCrateChangelog<'a> {
    pub root: &'a Path,
    pub config: &'a Config,
    /// The crate's package name; `None` (an unreadable manifest) renders nothing.
    pub crate_name: Option<&'a str>,
    pub crate_dir: &'a Path,
    /// The previous tag, empty for a first tag.
    pub old_tag: &'a str,
    pub new_version: &'a str,
    pub new_tag: &'a str,
}

/// Render and stage one crate's changelog section for `new_tag`, returning
/// the files it changed and the provenance markers the bump commit carries.
pub(crate) fn render_one_crate_changelog(
    cl: &OneCrateChangelog<'_>,
    dry_run: bool,
    log: &StageLogger,
) -> Result<(Vec<String>, Vec<String>)> {
    let targets: Vec<ChangelogTarget> = cl
        .crate_name
        .map(|name| ChangelogTarget {
            crate_name: name.to_string(),
            crate_dir: cl.crate_dir.to_path_buf(),
            from_tag: (!cl.old_tag.is_empty()).then(|| cl.old_tag.to_string()),
            to_version: cl.new_version.to_string(),
            full_tag: cl.new_tag.to_string(),
        })
        .into_iter()
        .collect();
    let cl_config = changelog_config_for(Some(cl.config));
    let mut routing = ChangelogRouting::from_config(&cl_config);
    // `--crate <name>` on a per-crate workspace counts one crate, so the
    // renderer needs the full root-routed crate set to tell an existing
    // `### <crate>` subsection from a foreign heading.
    routing.root_crate_names =
        crate::commands::changelog_sync::config_root_crate_names(cl.config, routing.root_crates);
    let changed = render_and_stage_changelogs(cl.root, &targets, &routing, dry_run, log)?;
    // A crate earns a provenance marker only when its own CHANGELOG.md was
    // regenerated, so the publish guard never forgives drift in a file the
    // tool did not touch.
    let marker_crates: Vec<(String, PathBuf, String)> = targets
        .iter()
        .map(|t| {
            (
                t.crate_name.clone(),
                t.crate_dir.clone(),
                t.to_version.clone(),
            )
        })
        .collect();
    let markers = crate::commands::changelog_sync::changelog_provenance_markers(
        cl.root,
        &marker_crates,
        &changed,
    );
    Ok((changed, markers))
}

/// The inputs of a single-crate bump commit ([`commit_single_crate_bump`]).
pub(crate) struct SingleCrateBump<'a> {
    /// The project root, the config's directory.
    pub root: &'a Path,
    /// The crate's `path:`, relative to `root`.
    pub path: &'a str,
    pub new_version: &'a str,
    pub new_tag: &'a str,
    /// The previous tag; empty on a first tag.
    pub old_tag: &'a str,
    /// The name the `version_files` plan is reported under.
    pub owner: &'a str,
    pub config: &'a anodizer_core::config::Config,
    pub version_files: &'a [anodizer_core::config::VersionFileEntry],
    pub changelog_enabled: bool,
    pub dry_run: bool,
    pub skip_ci_suffix: &'a str,
}

/// Write one crate's version into its manifests, its enrolled
/// `version_files` and its changelog, and commit them with the lockfile
/// cargo refreshes, before the tag is cut. A dry run previews every write
/// and commits nothing.
pub(crate) fn commit_single_crate_bump(
    bump: &SingleCrateBump<'_>,
    log: &StageLogger,
) -> Result<()> {
    let SingleCrateBump {
        root,
        path,
        new_version,
        new_tag,
        old_tag,
        owner,
        config,
        version_files,
        changelog_enabled,
        dry_run,
        skip_ci_suffix,
    } = *bump;
    let body = |dry_run: bool, log: &StageLogger| -> Result<()> {
        let (crate_name, dep_modified) =
            sync_single_crate_manifests(root, path, new_version, dry_run, log)?;

        // The version_files rewrite runs in a dry run too, so the preview reports
        // the per-file replacement counts the real run makes; with no previous tag
        // there is no old version to rewrite from.
        let vf_changed = match git::version_from_tag(old_tag) {
            Some(ref old) => {
                let vf_plan = version_files_plan(version_files, old, new_version, owner)?;
                rewrite_and_stage_version_files(root, &vf_plan, dry_run, log)?
            }
            None => Vec::new(),
        };

        let (cl_changed, cl_markers) = if changelog_enabled {
            render_one_crate_changelog(
                &OneCrateChangelog {
                    root,
                    config,
                    crate_name: crate_name.as_deref(),
                    crate_dir: &root.join(path),
                    old_tag,
                    new_version,
                    new_tag,
                },
                dry_run,
                log,
            )?
        } else {
            (Vec::new(), Vec::new())
        };

        if dry_run {
            return Ok(());
        }
        // The lockfile is refreshed so the tagged commit's Cargo.lock matches its
        // manifests; a stale one is rewritten by the first `cargo test` of a
        // before hook and dirties the tree.
        let lockfile = refresh_cargo_lock(root, &root.join(path), log)?;
        let cargo_toml = format!("{path}/Cargo.toml");
        let mut files_to_stage: Vec<&str> = vec![&cargo_toml];
        files_to_stage.extend(lockfile.as_deref());
        for f in dep_modified.iter().chain(&vf_changed).chain(&cl_changed) {
            if !files_to_stage.contains(&f.as_str()) {
                files_to_stage.push(f);
            }
        }
        // A failed commit stops the run before any tag exists: a tag on a commit
        // whose manifest does not carry the new version ships the wrong version.
        git::stage_and_commit_in(
            root,
            &files_to_stage,
            &crate::commands::changelog_sync::commit_message_with_markers(
                git::release_bump_subject(
                    &git::release_bump_summary([(
                        crate_name.as_deref().unwrap_or(owner),
                        new_version,
                    )]),
                    skip_ci_suffix,
                ),
                &cl_markers,
            ),
            false,
            log,
        )?;
        Ok(())
    };
    refuse_writes_over_edits(root, dry_run, false, log, |log| body(false, log))?;
    if dry_run {
        return body(true, log);
    }
    guard_the_writeback(root, || body(false, log))
}
