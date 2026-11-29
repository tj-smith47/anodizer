use super::*;

/// Resolve the crate selection (`--all` + change detection, `--all --force`,
/// explicit `--crate` list, or tags-at-HEAD default) and topologically sort it.
pub(crate) fn resolve_selected_crates(
    opts: &ReleaseOpts,
    repo_root: &Path,
    all_known_crates: &[CrateConfig],
    config: &Config,
    log: &StageLogger,
) -> Result<Vec<String>> {
    let selected = if opts.all {
        if opts.force {
            all_known_crates.iter().map(|c| c.name.clone()).collect()
        } else {
            // Crate pathspecs join to the config's directory, as they do for
            // `tag`, `changelog` and `bump` (`project_root_for`), so change
            // detection reads the same paths from any working directory.
            let workspace_root =
                crate::commands::helpers::project_root_for(opts.config_override.as_deref())?;
            // A tag withdrawn on the remote for a re-cut, which this clone
            // still holds, is not a crate's last tag, as `tag` reads it.
            let rehearsal = opts.snapshot || opts.dry_run || opts.nightly;
            let choice = git::release_remote_choice_in(&workspace_root, config);
            choice.report_fallback(log, rehearsal);
            let remote_tags = if rehearsal {
                git::RemoteTags::read_rehearsal(&workspace_root, &choice.name)
            } else {
                git::RemoteTags::read(&workspace_root, &choice.name)
            };
            remote_tags.report_unreadable(log, rehearsal);
            detect_changed_crates(
                &workspace_root,
                all_known_crates,
                config.git.as_ref(),
                config.monorepo_tag_prefix(),
                remote_tags.names(),
                log,
            )?
        }
    } else if !opts.crate_names.is_empty() {
        opts.crate_names.clone()
    } else {
        // Default: read tags pointing at HEAD and map each to a crate.
        map_head_tags_to_crates(repo_root, all_known_crates, config.git.as_ref(), log)?
    };
    Ok(topo_sort_selected(all_known_crates, &selected))
}

/// Read tags pointing at HEAD and resolve each to a crate name via
/// per-crate `tag_template` prefix matching.
///
/// Tags that don't match any configured crate are silently ignored — this
/// allows foreign tags to coexist without aborting the release pipeline.
/// Before matching, the tag set is routed through the shared ignore filters
/// (`git.ignore_tags` globs, `git.ignore_tag_prefixes`, and the unconditional
/// nightly-shape exclusion) so a stranded per-crate nightly tag at HEAD can
/// never drive stable crate selection — the tags anodizer's own nightly runs
/// create would otherwise scope the release to whichever crates last had a
/// nightly, collapsing the shard target matrix.
///
/// Returns an empty vec when HEAD has no tags; the caller treats that as a
/// no-op.
pub(crate) fn map_head_tags_to_crates(
    repo_root: &Path,
    all_known_crates: &[CrateConfig],
    git_config: Option<&anodizer_core::config::GitConfig>,
    log: &StageLogger,
) -> Result<Vec<String>> {
    let head_tags =
        git::get_tags_at_head_in(repo_root).with_context(|| "failed to read tags at HEAD")?;
    if head_tags.is_empty() {
        // A dry run, snapshot or other tagless mode goes on over every crate,
        // so this line names only what the tags selected; the no-op line is
        // the caller's, printed when the run does stop.
        log.verbose("no tags at HEAD; no crate is selected by a tag");
        return Ok(Vec::new());
    }
    log.verbose(&format!("tags at HEAD = {}", head_tags.join(", ")));
    Ok(select_crates_for_head_tags(
        &head_tags,
        all_known_crates,
        git_config,
        log,
    ))
}

/// The whole selection pipeline for an already-read HEAD tag list: ignore /
/// nightly filtering first, then tag→crate mapping. Everything that decides
/// WHICH crates a tag list selects — including the filter step — lives here,
/// so it is unit-testable without a git fixture; the wrapper above only adds
/// the `git::get_tags_at_head_in` read.
pub(crate) fn select_crates_for_head_tags(
    head_tags: &[String],
    all_known_crates: &[CrateConfig],
    git_config: Option<&anodizer_core::config::GitConfig>,
    log: &StageLogger,
) -> Vec<String> {
    let kept = git::filter_ignored_tags(head_tags, git_config, None);
    for dropped in head_tags.iter().filter(|t| !kept.contains(t)) {
        log.verbose(&format!(
            "excluded tag '{dropped}' from crate selection (ignored or nightly-shaped)"
        ));
    }
    select_crates_for_tags(&kept, all_known_crates, log)
}

/// Map a concrete list of tags to the set of crates they select, in
/// first-seen order, deduped by name.
///
/// Split out of [`map_head_tags_to_crates`] so the selection logic — the
/// lockstep tie-tier expansion that the whole `--publish-only` fix turns on
/// — is unit-testable without a git fixture. The only thing the wrapper adds
/// is reading `git::get_tags_at_head_in`; everything that decides WHICH crates
/// a tag selects lives here.
pub(crate) fn select_crates_for_tags(
    head_tags: &[String],
    all_known_crates: &[CrateConfig],
    log: &StageLogger,
) -> Vec<String> {
    let mut selected: Vec<String> = Vec::new();
    for tag in head_tags {
        let matches = resolve_tag_to_crates(tag, all_known_crates);
        if matches.is_empty() {
            log.verbose(&format!(
                "skipped tag '{}' — matches no configured crate",
                tag
            ));
            continue;
        }
        for c in matches {
            if !selected.contains(&c.name) {
                selected.push(c.name.clone());
                log.verbose(&format!("tag '{}' → crate '{}'", tag, c.name));
            }
        }
    }
    selected
}

/// Resolve a single tag to EVERY crate sharing the longest-matching
/// `tag_template` prefix tier.
///
/// In a lockstep workspace every crate carries the SAME `tag_template`
/// (e.g. `v{{ Version }}`), so a single pushed tag (`v1.0.0`) legitimately
/// means "release ALL crates", not just the first-declared one. The
/// singular resolver returned only the first match, which silently dropped
/// every sibling crate — including a binary/artifact-publishing crate whose
/// `publish:` block (scoop / chocolatey / winget / aur / nix) then never ran
/// because the publish stage's effective-crate set was scoped to the wrong
/// (first-declared, publisher-less) crate. Returning the whole tie-tier keeps
/// the bin crate in the selection so its publishers fire.
///
/// "Tier" = the set of crates whose extracted prefix has the maximum length
/// among all crates matching `tag`. A more specific crate (`core-v`, length 6)
/// still wins exclusively over a shorter sibling (`v`, length 1) — the
/// per-crate INDEPENDENT-tag workspace mode is unchanged, because distinct
/// tags at HEAD each resolve to their own single longest-prefix crate.
/// Declaration order within the winning tier is preserved.
pub(crate) fn resolve_tag_to_crates<'a>(
    tag: &str,
    crates: &'a [CrateConfig],
) -> Vec<&'a CrateConfig> {
    let mut best_len: Option<usize> = None;
    let mut matched: Vec<(&CrateConfig, usize)> = Vec::new();
    for c in crates {
        let prefix = git::per_crate_tag_prefix(&c.name, &c.tag_family_template());
        if tag.starts_with(&prefix) {
            let remainder = &tag[prefix.len()..];
            let is_version = remainder
                .split('.')
                .next()
                .is_some_and(|s| !s.is_empty() && s.chars().all(|ch| ch.is_ascii_digit()));
            if is_version {
                let len = prefix.len();
                best_len = Some(best_len.map_or(len, |b| b.max(len)));
                matched.push((c, len));
            }
        }
    }
    let Some(best) = best_len else {
        return Vec::new();
    };
    matched
        .into_iter()
        .filter(|(_, len)| *len == best)
        .map(|(c, _)| c)
        .collect()
}

/// Stages snapshot mode auto-skips: every stage that performs an external
/// upload with no snapshot-aware internal gate. Deliberately NARROWER than
/// [`anodizer_core::stages::UPSTREAM_STAGES`]: the remaining upstream
/// stages (`release`, `docker`, `docker-sign`, `verify-release`) gate their
/// upstream side effects on snapshot mode internally (the release stage
/// short-circuits, docker's push flag is disabled) and keep local work
/// worth running in a snapshot. Held as a subset of `UPSTREAM_STAGES` by
/// test so a future upstream stage must be classified here explicitly.
pub(crate) const SNAPSHOT_AUTO_SKIP: &[&str] =
    &["publish", "snapcraft-publish", "blob", "announce"];

/// Merge CLI / workspace / snapshot-implied skip stages into one list.
/// Snapshot mode auto-skips [`SNAPSHOT_AUTO_SKIP`]. What an entry implies
/// (`publish` skips `announce`) is read by `Context::should_skip` from
/// `anodizer_core::context::SKIP_IMPLICATIONS`.
pub(crate) fn compute_skip_stages(
    mut skip_stages: Vec<String>,
    workspace_skip: &[String],
    snapshot: bool,
) -> Vec<String> {
    helpers::merge_skip_stages(&mut skip_stages, workspace_skip);
    if snapshot {
        helpers::merge_skip_stages(&mut skip_stages, SNAPSHOT_AUTO_SKIP);
    }
    skip_stages
}

/// Detect which crates have changes since their last tag, read among
/// `remote`'s tag names when given (the names a listed remote holds, as the
/// bump base is read), else among every tag of the checkout.
pub(crate) fn detect_changed_crates_pub(
    workspace_root: &Path,
    crates: &[CrateConfig],
    git_config: Option<&anodizer_core::config::GitConfig>,
    monorepo_prefix: Option<&str>,
    remote: Option<&std::collections::HashSet<String>>,
    log: &StageLogger,
) -> Result<Vec<String>> {
    detect_changed_crates(
        workspace_root,
        crates,
        git_config,
        monorepo_prefix,
        remote,
        log,
    )
}

pub(crate) fn detect_changed_crates(
    workspace_root: &Path,
    crates: &[CrateConfig],
    git_config: Option<&anodizer_core::config::GitConfig>,
    monorepo_prefix: Option<&str>,
    remote: Option<&std::collections::HashSet<String>>,
    log: &StageLogger,
) -> Result<Vec<String>> {
    // Log when ignore_tags/ignore_tag_prefixes contain template expressions
    // but template_vars are not yet available (None is passed below).
    if let Some(gc) = git_config {
        let has_templates = gc
            .ignore_tags
            .as_ref()
            .is_some_and(|tags| tags.iter().any(|t| t.contains("{{")))
            || gc
                .ignore_tag_prefixes
                .as_ref()
                .is_some_and(|pfx| pfx.iter().any(|p| p.contains("{{")));
        if has_templates {
            log.debug(
                "ignore_tags/ignore_tag_prefixes templates not rendered during \
                 change detection (template vars not yet available)",
            );
        }
    }

    let mut changed = vec![];
    let mut oldest_tag: Option<(git::SemVer, String)> = None;

    for c in crates {
        let template = c.tag_family_template();
        let latest_tag = git::find_latest_tag_matching_among_in(
            workspace_root,
            &template,
            git_config,
            None,
            monorepo_prefix,
            remote,
        )?;
        match &latest_tag {
            None => {
                log.verbose(&format!("crate '{}' has no tag, so it is selected", c.name));
                changed.push(c.name.clone());
            }
            Some(tag) => {
                if git::has_changes_since_in(workspace_root, tag, &c.path)? {
                    log.verbose(&format!("crate '{}' changed since {tag}", c.name));
                    changed.push(c.name.clone());
                } else {
                    log.verbose(&format!("crate '{}' is unchanged since {tag}", c.name));
                }
                // Track the earliest tag for workspace-level check
                if let Some(sv) = git::family_tag_version(tag, &template, monorepo_prefix, &[])
                    && oldest_tag.as_ref().is_none_or(|(osv, _)| sv < *osv)
                {
                    oldest_tag = Some((sv, tag.clone()));
                }
            }
        }
    }

    // A crate depending on a changed crate, and a crate under a changed
    // crate's tag, are selected too, until neither adds one.
    loop {
        let before = changed.len();
        changed = expand_to_shared_tags(crates, propagate_dependents(crates, changed), log);
        if changed.len() == before {
            break;
        }
    }

    // Check workspace-level files against the oldest tag
    if let Some((_, ref tag)) = oldest_tag {
        let ws_changed = check_workspace_files_changed(workspace_root, tag)?;
        if ws_changed {
            // Include all crates
            return Ok(crates.iter().map(|c| c.name.clone()).collect());
        }
    }

    Ok(changed)
}

/// Every crate cut under the tag of a changed crate: crates sharing one tag
/// family release as one unit, so a change to one of them releases all of
/// them, as the tags at HEAD select them.
pub(crate) fn expand_to_shared_tags(
    crates: &[CrateConfig],
    changed: Vec<String>,
    log: &StageLogger,
) -> Vec<String> {
    let families: Vec<String> = crates
        .iter()
        .filter(|c| changed.contains(&c.name))
        .map(|c| c.tag_family_template())
        .collect();
    let mut out = changed;
    for c in crates {
        if !out.contains(&c.name) && families.contains(&c.tag_family_template()) {
            log.verbose(&format!(
                "crate '{}' shares the tag of a changed crate, so it is selected",
                c.name
            ));
            out.push(c.name.clone());
        }
    }
    out
}

/// Transitively propagate changed crates via `depends_on`.
///
/// If crate B depends on changed crate A, B is also included. Repeats until
/// the set stabilises (fixed-point loop).
pub(crate) fn propagate_dependents(crates: &[CrateConfig], changed: Vec<String>) -> Vec<String> {
    use std::collections::HashSet;

    let changed_set: HashSet<String> = changed.iter().cloned().collect();
    let mut result_set = changed_set;

    loop {
        let mut added = false;
        for c in crates {
            if result_set.contains(&c.name) {
                continue;
            }
            if let Some(deps) = &c.depends_on
                && deps.iter().any(|dep| result_set.contains(dep))
            {
                result_set.insert(c.name.clone());
                added = true;
            }
        }
        if !added {
            break;
        }
    }

    // Preserve original order from `changed`, then append newly added crates
    let mut propagated: Vec<String> = Vec::new();
    for name in &changed {
        if result_set.contains(name) {
            propagated.push(name.clone());
        }
    }
    for c in crates {
        if result_set.contains(&c.name) && !changed.contains(&c.name) {
            propagated.push(c.name.clone());
        }
    }
    propagated
}

/// Check if workspace-level files (Cargo.toml, Cargo.lock) changed since tag.
///
/// Pathspecs resolve against `workspace_root` (the discovered Cargo root), not
/// the process CWD, so a `release --all` from a subdirectory inspects the root
/// manifests rather than the subdir's own `Cargo.toml`/`Cargo.lock`.
pub(crate) fn check_workspace_files_changed(workspace_root: &Path, tag: &str) -> Result<bool> {
    // The workspace manifest and lockfile sit beside the workspace root, which
    // is above the config's directory for a config in `crates/.anodizer.yaml`.
    let cargo_dir = anodizer_core::config::cargo_lock_root(workspace_root)
        .unwrap_or_else(|| workspace_root.to_path_buf());
    let files: Vec<String> = ["Cargo.toml", "Cargo.lock"]
        .iter()
        .map(|name| {
            anodizer_core::path_util::display_under_root(workspace_root, &cargo_dir.join(name))
        })
        .collect();
    let files: Vec<&str> = files.iter().map(String::as_str).collect();
    anodizer_core::git::paths_changed_since_tag_in(workspace_root, tag, &files)
}

/// Topologically sort the selected crates respecting depends_on order.
pub(crate) fn topo_sort_selected(all_crates: &[CrateConfig], selected: &[String]) -> Vec<String> {
    let selected_set: std::collections::HashSet<&str> =
        selected.iter().map(|s| s.as_str()).collect();

    let items: Vec<(String, Vec<String>)> = all_crates
        .iter()
        .filter(|c| selected_set.contains(c.name.as_str()))
        .map(|c| (c.name.clone(), c.depends_on.clone().unwrap_or_default()))
        .collect();

    anodizer_core::util::topological_sort(&items)
}
