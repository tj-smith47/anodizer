use super::*;

/// Run `anodizer tag`: resolve the next version for every unit the repo shape
/// dispatches, write it back, and cut the tag.
pub(crate) fn run(opts: TagOpts) -> Result<()> {
    take_dry_run_stops();
    let log = StageLogger::new(
        "tag",
        Verbosity::from_flags(opts.quiet, opts.verbose, opts.debug),
    );
    let dry_run = opts.dry_run;
    let result = run_inner(opts);
    // A refusal a dry run warned about is repeated below the preview; a
    // run that failed prints its error instead.
    if result.is_ok() {
        if !dry_run {
            fetch_listed_tags(&log);
        }
        repeat_dry_run_stops(&log);
    } else {
        take_dry_run_stops();
    }
    result
}

fn run_inner(mut opts: TagOpts) -> Result<()> {
    // The changelog heading and the API tag's tagger date read the source
    // date, so a malformed value stops the run before any file is written.
    anodizer_core::sde::ambient_epoch_with_env(&anodizer_core::env_source::ProcessEnvSource)?;
    // The project root is the config's directory, as `release` reads it, so a
    // crate `path:` names the same directory in every command.
    let workspace_root_path =
        crate::commands::helpers::project_root_for(resolve_config_path(&opts).as_deref())?;
    // Load the full config + Cargo workspace once so all downstream helpers
    // share the same parse (eliminates the previous triple workspace-file
    // read on lockstep repos).
    let loaded_config: anodizer_core::config::Config = load_config_at(&opts, &workspace_root_path)?;
    refuse_a_layout_cargo_refuses(&workspace_root_path, loaded_config.crate_universe(), "tag")?;
    let loaded_workspace: Option<WorkspaceInfo> = load_workspace(&workspace_root_path)?;
    refuse_a_workspace_version_above_the_root(
        &workspace_root_path,
        Some(&loaded_config),
        loaded_workspace.as_ref(),
        "tag",
    )?;

    // `--crate` naming the shared-root aggregate itself selects the same unit
    // a bare `tag` releases (the aggregate's name never appears in the crate
    // universe), so the flag is dropped and the run proceeds exactly as an
    // unfiltered tag. Rejecting it would break scripted `tag --crate $PROJECT`
    // invocations on lockstep repos, where that spelling has always meant
    // repo-level tagging.
    if let Some(ref name) = opts.crate_name
        && shared_root_aggregate_name(
            &workspace_root_path,
            &loaded_config,
            loaded_workspace.as_ref(),
        ) == Some(name.as_str())
    {
        opts.crate_name = None;
    }

    let tag_config = loaded_config.tag.clone().unwrap_or_default();
    let git_config: Option<anodizer_core::config::GitConfig> = loaded_config.git.clone();

    // tag_pre_hooks / tag_post_hooks apply to EVERY tagging shape; extracted
    // before shape dispatch so the per-crate engine receives them too.
    let pre_hooks = tag_config.tag_pre_hooks.clone().unwrap_or_default();
    let post_hooks = tag_config.tag_post_hooks.clone().unwrap_or_default();

    // Reject an incoherent flat-aggregate config (members sharing one tag prefix
    // but disagreeing on `[package].version`) before any work, identically to
    // `changelog` and `bump`.
    guard_flat_aggregate_coherence(
        Some(&loaded_config),
        loaded_workspace.as_ref(),
        &workspace_root_path,
    )?;

    let mut cfg = ResolvedConfig::from_config(&loaded_config, &opts);

    // Validate + normalize the explicit `--version` override once, up front, so
    // an ill-formed value fails before any git/manifest work. The bare
    // `MAJOR.MINOR.PATCH[-pre][+build]` form is retained (the configured tag
    // prefix is re-applied at tag-creation time); accepting both `1.2.3` and
    // `v1.2.3` is exactly `parse_semver`'s contract.
    let version_override: Option<String> = match opts.version_override.as_deref() {
        Some(raw) => {
            let sv = git::parse_semver(raw)
                .map_err(|_| refusal!("--version {:?} is not a valid semver version", raw))?;
            Some(sv.normalized_version_string())
        }
        None => None,
    };

    // `effective_push` per-path resolution is computed at each call site so the
    // per-crate path can carry its own (true) default.
    let remote_choice = match opts.push_remote.as_deref() {
        Some(remote) => git::ReleaseRemote {
            name: remote.to_string(),
            unmatched: None,
        },
        None => git::release_remote_choice_in(&workspace_root_path, &loaded_config),
    };
    let remote = remote_choice.name.clone();
    let config_push = tag_config.push;
    // Signed-tag selection is workspace-global: resolved once here and threaded
    // to every tag-creation call site (single/lockstep closure, github-api
    // fallback, and the per-crate engine) so no dispatch shape can diverge.
    let effective_sign = resolve_effective_sign(&opts, tag_config.sign);

    // Repo shape drives every multi-crate decision below — the
    // custom-tag/--version validation errors, the `release_branches`
    // guard's output dialect, and the per-crate dispatch itself. Resolve
    // it ONCE, and fold it into the ONE dispatch decision
    // (`dispatch_groups`), so those paths always agree.
    let repo_shape = detect_repo_shape(
        &workspace_root_path,
        Some(&loaded_config),
        loaded_workspace.as_ref(),
    );

    // A one-entry `crates:` repo is that crate: a plain `tag` resolves it
    // exactly as `tag --crate <name>` does (its tag family, its path, its
    // `version_sync` and `version_files`), so both spellings write the same
    // manifest, make the same bump commit and cut the same tag.
    if opts.crate_name.is_none()
        && matches!(repo_shape, RepoShape::Single)
        && let [only] = loaded_config.crate_universe().as_slice()
    {
        opts.crate_name = Some(only.name.clone());
    }

    // When --crate is given, look up the crate in config and derive the tag
    // prefix from its tag_template.  Also capture the crate path to
    // scope change detection to only that directory.
    //
    // An unknown name is a hard error: the repo-level
    // path below tags with the default `v` prefix and NO path scoping, so a
    // typo'd `--crate` would cut (and possibly push) a wrong repo-wide tag.
    // A KNOWN crate whose template has no extractable prefix is a distinct
    // condition and stays valid — it tags under the canonical `<name>-v`
    // fallback family (`git::per_crate_tag_prefix`), same as the per-crate
    // engine and the changelog's crate selection.
    let mut crate_path: Option<String> = None;
    let mut version_sync_enabled = false;
    let mut crate_version_files = top_level_version_files(&loaded_config);
    if let Some(ref crate_name) = opts.crate_name {
        crate::commands::helpers::validate_selection_against_universe(
            &loaded_config,
            std::slice::from_ref(crate_name),
            None,
        )?;
        let info = load_crate_tag_info(&loaded_config, crate_name).ok_or_else(|| {
            refusal!(
                "--crate '{}': crate resolved but its tag info could not be loaded",
                crate_name
            )
        })?;
        cfg.tag_prefix = info.tag_prefix;
        crate_path = Some(info.path);
        version_sync_enabled = info.version_sync;
        crate_version_files = info.version_files;
    }

    // Where crates tag on their own cadence, `tag --crate <name>` runs the one
    // release group holding the crate through the engine of the bare loop, so
    // both spellings cut the same tags and write the same files. A custom tag
    // names one tag and keeps the single-unit path below.
    let crate_group: Option<Vec<CrateConfig>> = match (opts.crate_name.as_deref(), &repo_shape) {
        _ if cfg.custom_tag.is_some() => None,
        (Some(name), RepoShape::PerCrate(groups)) => groups
            .iter()
            .find(|g| g.iter().any(|c| c.name == name))
            .cloned(),
        (Some(_), RepoShape::FlatAggregate(crates)) => Some(crates.clone()),
        _ => None,
    };

    // A lockstep workspace cuts its one version in every tag family its
    // crates declare: the first prefix scans for the previous tag and the
    // rest are cut beside it.
    let mut sibling_prefixes: Vec<String> = Vec::new();
    if opts.crate_name.is_none() && matches!(repo_shape, RepoShape::Lockstep) {
        let mut prefixes = lockstep_tag_prefixes(&loaded_config, &cfg.tag_prefix);
        if !prefixes.is_empty() {
            cfg.tag_prefix = prefixes.remove(0);
            sibling_prefixes = prefixes;
        }
    }

    // A `--crate` whose manifest inherits `[workspace.package].version` is
    // bumped through that field: alone it takes the workspace bump, and
    // beside other released inheritors it may only be tagged at the version
    // they share.
    let crate_inherits: Option<(String, Vec<String>)> =
        match (opts.crate_name.as_deref(), crate_path.as_deref()) {
            (Some(name), Some(path)) => {
                let crate_dir = workspace_root_path.join(path);
                anodizer_core::config::inherited_package_version(&crate_dir).map(|inherited| {
                    let siblings = inheriting_crates_outside(
                        &loaded_config,
                        &workspace_root_path,
                        &[name],
                        &crate_dir,
                    );
                    (inherited, siblings)
                })
            }
            _ => None,
        };

    // custom_tag is incompatible with per-crate mode: the whole point of a
    // custom tag is to override version computation for one unit. In per-crate
    // mode there is no single unit — use --crate to target a specific crate.
    if let Some(ref ct) = cfg.custom_tag
        && opts.crate_name.is_none()
        && matches!(repo_shape, RepoShape::PerCrate(_))
    {
        refuse!(
            "--custom-tag {:?} is incompatible with per-crate workspace mode; \
             pass --crate <name> to override a single crate's tag",
            ct
        );
    }

    // `--version` sets ONE version. In per-crate / flat-aggregate dispatch there
    // is no single versioned unit — applying one version across independently
    // versioned crates would corrupt their cadences — so reject it unless
    // `--crate <name>` narrows to a single crate (which routes through the
    // single-crate derivation path below where the override is honored).
    if let Some(ref v) = version_override
        && opts.crate_name.is_none()
        && matches!(
            repo_shape,
            RepoShape::PerCrate(_) | RepoShape::FlatAggregate(_)
        )
    {
        refuse!(
            "--version {:?} is incompatible with per-crate workspace mode; \
             pass --crate <name> to set a single crate's version",
            v
        );
    }

    // Per-crate / hybrid-workspace dispatch decision: when no --crate is given
    // and the repository has per-crate versions (anodizer workspaces: or
    // multiple crates: entries without a lockstep [workspace.package].version),
    // delegate to the multi-crate handler which runs change detection, bumps
    // all selected crates in one commit, creates per-crate tags, and pushes
    // atomically.
    //
    // A `FlatAggregate` (shared-prefix flat `crates:` list, no
    // `[workspace.package].version`) has its versions in N per-crate
    // `[package].version` manifests, so it is bumped by the per-crate engine
    // applied as ONE group: that creates the single shared tag (its built-in
    // dedup) and the one collapsed root changelog section. A custom tag names
    // ONE explicit tag for the shared unit; it is honored by the lockstep
    // custom-tag fall-through below. The per-crate engine ignores
    // `custom_tag`, so a `FlatAggregate` WITH a custom tag stays out of the
    // group dispatch.
    let is_flat_aggregate = matches!(repo_shape, RepoShape::FlatAggregate(_));
    let crate_flag = crate_group.is_some().then(|| version_override.clone());
    let dispatch_groups: Option<Vec<Vec<CrateConfig>>> = if let Some(group) = crate_group {
        Some(vec![group])
    } else if opts.crate_name.is_none() {
        match repo_shape {
            RepoShape::PerCrate(groups) => Some(groups),
            RepoShape::FlatAggregate(crates) if cfg.custom_tag.is_none() => Some(vec![crates]),
            // Genuine Cargo-workspace lockstep, single-crate repos, and a
            // `FlatAggregate` carrying a custom tag keep the existing
            // fall-through paths below.
            RepoShape::Single | RepoShape::Lockstep | RepoShape::FlatAggregate(_) => None,
        }
    } else {
        None
    };

    // Merge verbose from config (config verbose=true enables verbose unless
    // the CLI says quiet); built once here so the guard and both dispatch
    // paths share one logger.
    let config_verbose = tag_config.verbose.unwrap_or(false);
    let effective_verbose = opts.verbose || (config_verbose && !opts.quiet);
    let log = StageLogger::new(
        "tag",
        Verbosity::from_flags(opts.quiet, effective_verbose, opts.debug),
    );

    // Refresh CHANGELOG.md into the version-bump commit (riding the same
    // `git add` as the Cargo.toml / version_files edits) when `changelog:` is
    // configured and not skipped — `tag` is what release CI runs, so without
    // this the changelogs rot between releases even though `bump` refreshes them.
    let changelog = ChangelogFlag::of(Some(&loaded_config), opts.changelog);
    let changelog_enabled = changelog.enabled;

    // Previous-tag resolution must reflect the REMOTE's tags. The local
    // clone can be stale: a tag deleted on the remote for a re-cut can survive locally
    // (in this or another clone) and would otherwise silently create the NEXT
    // version when the SAME one should be cut again. One ls-remote call per
    // invocation; every tag read below shares the result. A remote that does
    // not answer stops a real run before any write; a dry run reads local
    // tags with a warning.
    remote_choice.report_fallback(&log, false);
    let remote_tags =
        git::RemoteTags::read_for_a_tag_run(&workspace_root_path, &remote, &log, opts.dry_run)?;
    let reads = TagReads {
        root: &workspace_root_path,
        git_config: git_config.as_ref(),
        remote: &remote_tags,
    };

    // `release_branches` guard, BEFORE shape dispatch so it protects every
    // tagging shape uniformly: a feature-branch run that opts into `--push`
    // could otherwise cut and push live tags off a non-release branch.
    // Bypass semantics match the single/lockstep path:
    // an explicit `--version` is an authoritative "tag exactly this" request,
    // and a custom tag has always been created before the branch check ran.
    // The output dialect follows the SAME dispatch decision the real dispatch
    // below consumes.
    if version_override.is_none() && cfg.custom_tag.is_none() && !cfg.release_branches.is_empty() {
        let current_branch = git::get_current_branch_in(&workspace_root_path)?;
        if !branch_matches(&current_branch, &cfg.release_branches) {
            let branch_skip = NoCut::NotReleaseBranch {
                branch: &current_branch,
                release_branches: &cfg.release_branches,
            };
            if dispatch_groups.is_some() && crate_flag.is_none() {
                // Per-crate consumers parse the `anodizer-output` lines; empty
                // payloads are the established "nothing tagged" shape.
                log.status(&branch_skip.line(&cfg));
                println!("anodizer-output crates=[]");
                println!("anodizer-output versions={{}}");
                return Ok(());
            }
            // Non-release branch: produce a hash-postfixed version, don't tag.
            let short_commit = git::get_short_commit_in(&workspace_root_path)?;
            let prev_tag = reads.previous_tag_name(&cfg)?;
            let base_version = match &prev_tag {
                Some(tag) => {
                    let sv = tag_base_version(&cfg, tag)?;
                    format!("{}.{}.{}", sv.major, sv.minor, sv.patch)
                }
                None => cfg.initial_version.clone(),
            };
            let hash_tag = format!("{}{}-{}", cfg.tag_prefix, base_version, short_commit);
            log.status(&branch_skip.line(&cfg));
            log.verbose(&format!("hash-postfixed version: {hash_tag}"));
            println!("new_tag={}", hash_tag);
            println!("old_tag={}", prev_tag.as_deref().unwrap_or(""));
            println!("part=none");
            return Ok(());
        }
    }

    // Submitter moderation-queue advisories are verbose-only; emit them once
    // off the single load (hidden at the default log level).
    crate::pipeline::emit_config_advisories(&loaded_config, &log);

    if let Some(groups) = dispatch_groups {
        // Faithful GitHub-API tagging is incompatible with the per-crate
        // engine's atomic branch+multi-tag push (per-tag API calls cannot
        // be atomic with the bump commit); silently falling back to local
        // tagging would ignore explicit config, so fail loudly instead.
        if cfg.git_api_tagging {
            refuse!(
                "git_api_tagging: true is not supported with per-crate tagging \
                 (per-crate tags are pushed atomically with the bump commit); \
                 remove git_api_tagging"
            );
        }
        log.status(&format!(
            "running auto-tag{}{}",
            if crate_flag.is_none() {
                " (per-crate)"
            } else {
                ""
            },
            if opts.dry_run { " (dry-run)" } else { "" }
        ));
        return run_per_crate_tag(
            PerCrateDispatch {
                groups,
                is_flat_aggregate,
                workspace_root: workspace_root_path.clone(),
                crate_flag,
            },
            &opts,
            &cfg,
            git_config.as_ref(),
            Some(&loaded_config),
            PushControls {
                remote: &remote,
                config_push,
                sign: effective_sign,
                changelog,
                pre_hooks: &pre_hooks,
                post_hooks: &post_hooks,
                remote_tags: &remote_tags,
            },
            &log,
        );
    }

    // Workspace-mode: with no --crate (or a --crate that is the only released
    // crate inheriting the shared field), treat a Cargo workspace whose
    // members inherit [workspace.package].version as a single versioned unit.
    // The tag-derived version gets applied to root Cargo.toml, every member
    // that inherits it and the workspace.dependencies version requirements
    // before the tag is created, so the tagged commit has Cargo.toml at the
    // version the tag advertises. A member writing its own version keeps it.
    let workspace_info: Option<&WorkspaceInfo> = if opts.crate_name.is_none()
        || crate_inherits
            .as_ref()
            .is_some_and(|(_, siblings)| siblings.is_empty())
    {
        loaded_workspace
            .as_ref()
            .filter(|ws| ws.workspace_package_version.is_some())
    } else {
        None
    };

    log.status(&format!(
        "running auto-tag{}",
        if opts.dry_run { " (dry-run)" } else { "" }
    ));

    // Helper closure to create a tag via the appropriate method, with
    // tag_pre_hooks / tag_post_hooks wrapping. Hooks receive template vars
    // `{{ .Tag }}`, `{{ .PrefixedTag }}`, `{{ .Version }}`, `{{ .PreviousTag }}`
    // and process env `ANODIZER_CURRENT_TAG` / `ANODIZER_PREVIOUS_TAG`.
    let strict = opts.strict;
    let tag_prefix_for_hooks = cfg.tag_prefix.clone();

    // A bare run is fully LOCAL (tag + bump commit both stay in the clone) in
    // every dispatch shape. `--push`, `tag.push=true`, or `--push-dry-run`
    // (preview) opt into pushing the bump commit (the branch HEAD) atomically
    // with the tag. A tag pushed without its bump commit (an orphan tag) is
    // only producible through the explicit `--push-tags-only` opt-in, never as
    // a silent default.
    //
    // `--push-dry-run` previews the push commands `--push` would run: treat it
    // as push-mode-on, but every `git push` is replaced by a "(dry-run) would
    // push …" log line.
    // `--push-tags-only` overrides `tag.push = true` config (an explicit CLI
    // choice beats persisted config, matching --no-push) and combines with
    // `--push-dry-run` as a preview of the tags-only push.
    let push_mode =
        !opts.push_tags_only && (resolve_effective_push(&opts, config_push) || opts.push_dry_run);

    // A signed tag and API tagging on a pushed tag are mutually exclusive: the
    // API path creates the tag object on the remote, where the user's local
    // GPG/SSH signing key cannot reach it, so honoring `--sign` there would
    // silently ship an UNSIGNED tag. Since signing is opt-in, an explicit
    // signature request must hard-error.
    if effective_sign && cfg.git_api_tagging && push_mode {
        refuse!(
            "signed tags (--sign / tag.sign) are incompatible with git_api_tagging \
             on a pushed tag: the GitHub API creates the tag object on the remote and \
             cannot apply your local GPG/SSH signature. Remove git_api_tagging to \
             create a signed tag locally, or drop --sign / tag.sign."
        );
    }

    let push_preview = opts.push_dry_run;
    let push_branch = if push_mode {
        Some(git::get_current_branch_in(&workspace_root_path)?)
    } else {
        None
    };

    // The git working dir is the discovered workspace root — bind once and
    // reuse across every tag so git ops run from the repo root even when the
    // command was invoked from a subdirectory.
    let cwd = workspace_root_path.clone();

    // Each entry is a tag with its own previous tag; every tag of one run
    // carries the same version and is pushed in the one push below.
    let create_tags = |tags: &[(String, Option<String>)], dry_run: bool| -> Result<()> {
        let Some((first, _)) = tags.first() else {
            return Ok(());
        };
        let version = first
            .strip_prefix(tag_prefix_for_hooks.as_str())
            .unwrap_or(first);
        let names: Vec<String> = tags.iter().map(|(t, _)| t.clone()).collect();

        if !pre_hooks.is_empty() {
            for (tag, prev) in tags {
                let tv = tag_hook_context(tag, version, prev.as_deref());
                run_hooks(
                    &pre_hooks,
                    "tag-pre",
                    &anodizer_core::config::HookListKey::new("tag.tag_pre_hooks"),
                    HookRunContext::new(dry_run, &log, Some(&tv)),
                )?;
            }
        }
        let create_local = || -> Result<()> {
            for tag in &names {
                git::create_tag_local_only(
                    &cwd,
                    tag,
                    &format!("Release {tag}"),
                    &remote,
                    dry_run,
                    effective_sign,
                    &log,
                )?;
            }
            Ok(())
        };

        // Whether the actual push step runs in dry-run/preview mode (creates
        // the tag locally but only prints the push commands).
        let push_dry = dry_run || push_preview;

        // The API tags a commit by SHA on the remote, so it can only run once
        // the bump commit is actually pushed — i.e. under a full branch+tag
        // push. Bare and --push-tags-only invocations fall through to the git
        // paths below: bare stays fully local (pushes nothing), and
        // --push-tags-only pushes the tag object via git (the API cannot
        // reference a commit the remote doesn't yet have).
        if cfg.git_api_tagging && push_mode {
            log.verbose("using GitHub API for tagging (git_api_tagging=true)");
            // Push the branch first so the bump commit reaches the remote,
            // THEN create the tag via the API (which references the
            // now-pushed HEAD commit).
            git::push_branch_and_tags_atomic_in(
                &cwd,
                &git::AtomicPushSpec {
                    remote: &remote,
                    branch: push_branch.as_deref(),
                    tags: &[],
                    dry_run: push_dry,
                    strict,
                },
                &log,
            )?;
            // Resolve the repo identity once (config override -> origin
            // remote) and hand it to the API tagger so it agrees with the
            // rest of the pipeline and does not re-parse the remote itself.
            let release_github = loaded_config
                .release
                .as_ref()
                .and_then(|r| r.github.as_ref());
            let gh = git::GhCli::for_urls(
                std::path::Path::new("gh"),
                loaded_config.github_urls.as_ref(),
            );
            // An Enterprise Server remote is not a github.com URL, so its
            // slug is read from the remote on any host.
            let slug = if git::gh_host_is_enterprise(gh.host_name()) {
                git::resolve_repo_slug_in(
                    release_github.map(|g| g.owner.as_str()),
                    release_github.map(|g| g.name.as_str()),
                    &cwd,
                )?
            } else {
                git::resolve_github_slug_in(
                    release_github.map(|g| g.owner.as_str()),
                    release_github.map(|g| g.name.as_str()),
                    &cwd,
                )?
            };
            for tag in &names {
                git::create_tag_via_github_api_in(
                    &cwd,
                    &remote,
                    &gh,
                    &slug,
                    tag,
                    &format!("Release {tag}"),
                    // The API creates the tag ref on the REMOTE, so it is a push
                    // operation: honour push-preview (`--push-dry-run`) as well as
                    // `--dry-run`. Passing the closure's `dry_run` here would make
                    // the real `gh api` call during a preview and orphan the tag on
                    // a commit no pushed branch contains.
                    push_dry,
                    effective_sign,
                    &log,
                    strict,
                )?;
            }
        } else if push_mode {
            // Create the tags locally, then push branch + tags atomically so
            // neither an orphan tag NOR an orphan bump commit is possible.
            create_local()?;
            git::push_branch_and_tags_atomic_in(
                &cwd,
                &git::AtomicPushSpec {
                    remote: &remote,
                    branch: push_branch.as_deref(),
                    tags: &names,
                    dry_run: push_dry,
                    strict,
                },
                &log,
            )?;
        } else if opts.push_tags_only {
            // Deferred-branch pattern: the tag goes up now (triggering
            // tag-driven CI), the branch is advanced onto the bump commit by
            // the caller after publish succeeds.
            if cfg.git_api_tagging {
                log.verbose(
                    "git_api_tagging is set but --push-tags-only pushes the tag before its \
                     commit is on the remote; using git tag push (the API cannot reference \
                     an unpushed commit)",
                );
            }
            create_local()?;
            git::push_branch_and_tags_atomic_in(
                &cwd,
                &git::AtomicPushSpec {
                    remote: &remote,
                    branch: None,
                    tags: &names,
                    dry_run: push_dry,
                    strict,
                },
                &log,
            )?;
        } else {
            // No push selected: everything stays local. Pushing the tag here
            // without the branch would orphan the bump commit on the remote.
            create_local()?;
        }

        if !post_hooks.is_empty() {
            for (tag, prev) in tags {
                let tv = tag_hook_context(tag, version, prev.as_deref());
                run_hooks(
                    &post_hooks,
                    "tag-post",
                    &anodizer_core::config::HookListKey::new("tag.tag_post_hooks"),
                    HookRunContext::new(dry_run, &log, Some(&tv)),
                )?;
            }
        }
        Ok(())
    };

    // If custom_tag is set, use it directly
    if let Some(ref custom) = cfg.custom_tag {
        let new_tag = if custom.starts_with(&cfg.tag_prefix) {
            custom.clone()
        } else {
            format!("{}{}", cfg.tag_prefix, custom)
        };
        log.verbose(&format!("using custom tag {}", new_tag));
        let prev_for_custom = reads.previous_tag(&cfg).ok().flatten();
        super::family_ahead::refuse_an_unpushed_tag(
            &workspace_root_path,
            &remote_tags,
            &remote,
            [new_tag.as_str()],
            opts.dry_run,
            &log,
        )?;
        changelog.warn(&log);
        create_tags(&[(new_tag.clone(), prev_for_custom)], opts.dry_run)?;
        println!("new_tag={}", new_tag);
        println!("old_tag=");
        println!("part={}", Chosen::Custom.part());
        return Ok(());
    }

    // The `release_branches` guard already ran before shape dispatch (hoisted
    // so every tagging shape shares it); from here the branch is a release
    // branch or the guard was bypassed by --version / custom_tag.

    // Find previous tag
    let prev_tag = reads.previous_tag(&cfg)?;

    log.verbose(&format!(
        "previous tag = {}",
        prev_tag.as_deref().unwrap_or("(none)")
    ));

    // Check for changes since last tag.  When a crate path is known, scope
    // to that directory so unrelated commits don't trigger a spurious bump.
    let unit_paths: Vec<&str> = crate_path.as_deref().into_iter().collect();
    if let Some(ref tag) = prev_tag
        && !changed_since(&workspace_root_path, tag, &unit_paths)?
    {
        // An explicit `--version` is an authoritative release request, so it
        // forces past the "no changes since last tag" skip the same way
        // `force_without_changes` does (release-recovery re-tags often carry
        // no new commits).
        let force = version_override.is_some() || forced_without_changes(&cfg);
        if !force {
            log.status(&NoCut::NoChanges { since: Some(tag) }.line(&cfg));
            println!("new_tag={}", tag);
            println!("old_tag={}", tag);
            println!("part=none");
            return Ok(());
        }
        log.verbose(&format!(
            "no changes since {}, but force_without_changes is enabled",
            tag
        ));
    }

    // The current manifest version for this tagging unit: the workspace
    // `[workspace.package].version` in lockstep mode, else the crate's own
    // `Cargo.toml` (whether or not `version_sync` rewrites it, so a first tag
    // starts from it as a per-crate group's does). Read once and reused by the
    // demotion, the `cargo_ahead` release signal and the downgrade guard so
    // they never drift on which manifest they consult.
    let cargo_current_ver: Option<String> = if let Some(ws) = workspace_info {
        ws.workspace_package_version.clone()
    } else if let Some(path) = crate_path.as_deref() {
        crate_manifest_version(&workspace_root_path, path)
            .or_else(|| loaded_workspace.as_ref()?.workspace_package_version.clone())
    } else {
        repo_level_manifest_version(&workspace_root_path, &loaded_config)
    };

    // When a crate path is set, only commits that touched that directory count.
    let decision = window_decision(
        &workspace_root_path,
        &cfg,
        prev_tag.as_deref(),
        &unit_paths,
        cargo_current_ver.as_deref(),
    )?;
    let bump = decision.kind;
    log.verbose(&format!(
        "detected bump {bump} from {}",
        anodizer_core::text::count_noun(decision.commits, "commit", "commits")
    ));

    let version_flag = match version_override {
        Some(_) => VersionFlag::Given,
        None => VersionFlag::Unset,
    };
    let Some(plan) = planned_version(
        PlanInputs {
            cfg: &cfg,
            prev_tag: prev_tag.as_deref(),
            bump,
            cargo_current_ver: cargo_current_ver.clone(),
            version_override,
        },
        &log,
    )?
    else {
        let skip = NoCut::NoBump {
            decision: &decision,
            prev_tag: prev_tag.as_deref(),
            version_flag: Some("--version"),
        };
        log.status(&skip.line(&cfg));
        println!("new_tag={}", prev_tag.as_deref().unwrap_or(""));
        println!("old_tag={}", prev_tag.as_deref().unwrap_or(""));
        println!("part=none");
        return Ok(());
    };
    let TagPlan {
        new_tag,
        new_version,
        old_tag: old_tag_str,
        chosen,
        ..
    } = plan;
    let old_tag_str = old_tag_str.as_str();

    log.verbose(&format!("{} → {}", old_tag_str, new_tag));

    // Read before any write, so a sibling family already past the planned
    // version stops the run with nothing changed.
    let tags_to_cut = super::family_ahead::lockstep_tags_to_cut(
        &new_tag,
        old_tag_str,
        &new_version,
        &cfg,
        &sibling_prefixes,
        version_flag,
        reads,
        &log,
    )?;
    super::family_ahead::refuse_an_unpushed_tag(
        &workspace_root_path,
        &remote_tags,
        &remote,
        tags_to_cut.iter().map(|(tag, _)| tag.as_str()),
        opts.dry_run,
        &log,
    )?;

    if let (Some(name), Some(path), Some((inherited, siblings))) = (
        opts.crate_name.as_deref(),
        crate_path.as_deref(),
        crate_inherits.as_ref(),
    ) && !siblings.is_empty()
        && *inherited != new_version
    {
        refuse!(
            "cannot tag crate '{name}' at {new_version}: {}",
            anodizer_core::config::inherited_version_shared_conflict(
                &anodizer_core::config::InheritedManifests::of(
                    &workspace_root_path,
                    &workspace_root_path.join(path)
                ),
                inherited,
                siblings,
                bump_together_remedy(&loaded_config, name, siblings),
            )
        );
    }

    // When version_sync is enabled for this crate, update the Cargo.toml
    // version and commit before tagging so the tagged commit has the correct
    // version embedded.  This ensures cargo publish reads the right version.
    //
    // Also update intra-workspace dependency version specs so that other
    // crates referencing this one via path+version don't break.
    //
    // `[skip ci]` is opt-in via `tag.skip_ci_on_bump` (default off). It is NOT
    // a free CI-cost saving: the bump commit becomes the tag target, and a
    // `[skip ci]` tag target suppresses BOTH the master-push CI re-run AND any
    // `on: push: tags:` release trigger. It is only safe with a
    // `workflow_run`-triggered release; the tag-push pattern
    // must leave it off or the release silently never fires.
    changelog.warn(&log);
    if let Some(ws) = workspace_info {
        let root = workspace_root_path.as_path();
        // Lockstep moves every declared crate at once, so the enrollment is
        // every unit the shared resolver yields — a crate's own list, or the
        // top-level list it inherits — each rewritten with the shared old→new.
        let ws_units = enrolled_units(&loaded_config);
        let ws_old = git::version_from_tag(old_tag_str);
        let ws_from_tag = (!old_tag_str.is_empty()).then_some(old_tag_str);
        let cl_config = changelog_config_for(Some(&loaded_config));
        let cl_routing = ChangelogRouting::from_config(&cl_config);
        apply_workspace_bump(
            root,
            ws,
            &new_version,
            &WorkspaceBumpEdits {
                vf: VersionFilesBump {
                    old: ws_old.as_deref(),
                    units: &ws_units,
                },
                cl: ChangelogBump {
                    enabled: changelog_enabled,
                    from_tag: ws_from_tag,
                    full_tag: &new_tag,
                    routing: &cl_routing,
                },
            },
            opts.dry_run,
            cfg.skip_ci_on_bump,
            &log,
        )?;
    } else if let Some(ref path) = crate_path
        && version_sync_enabled
    {
        commit_single_crate_bump(
            &SingleCrateBump {
                root: &workspace_root_path,
                path,
                new_version: &new_version,
                new_tag: &new_tag,
                old_tag: old_tag_str,
                owner: opts
                    .crate_name
                    .as_deref()
                    .unwrap_or(&loaded_config.project_name),
                config: &loaded_config,
                version_files: &crate_version_files,
                changelog_enabled,
                dry_run: opts.dry_run,
                skip_ci_suffix: skip_ci_suffix(cfg.skip_ci_on_bump),
            },
            &log,
        )?;
    } else if crate_path.is_some()
        && let Some(warning) = version_sync_off_warning(
            opts.crate_name
                .as_deref()
                .unwrap_or(&loaded_config.project_name),
            &crate_version_files,
            changelog_enabled,
        )
    {
        log.warn(&warning);
    } else if crate_path.is_none()
        && (!crate_version_files.is_empty() || changelog_enabled)
        && let Some(manifest_dir) = repo_level_manifest_dir(&loaded_config)
    {
        bump_repo_level(
            &workspace_root_path,
            &RepoLevelBump {
                manifest_dir: &manifest_dir,
                files: &crate_version_files,
                old_tag: old_tag_str,
                new_version: &new_version,
                new_tag: &new_tag,
                project_name: &loaded_config.project_name,
                config: &loaded_config,
                changelog_enabled,
                dry_run: opts.dry_run,
                skip_ci_suffix: skip_ci_suffix(cfg.skip_ci_on_bump),
            },
            &log,
        )?;
    }

    create_tags(&tags_to_cut, opts.dry_run)?;

    // The implicit default kept everything local; make that explicit so a
    // user expecting a published tag isn't surprised later. Stay silent when
    // the user explicitly chose --no-push / --push-tags-only (they picked a
    // push mode deliberately) or in any dry-run/preview mode (nothing was
    // created for real).
    if push_branch.is_none()
        && !opts.no_push
        && !opts.push_tags_only
        && !opts.dry_run
        && !opts.push_dry_run
    {
        log.status(&format!(
            "created {} locally; nothing was pushed — \
             pass --push to push the bump commit + {} atomically",
            tags_to_cut
                .iter()
                .map(|(t, _)| t.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            if tags_to_cut.len() == 1 {
                "tag"
            } else {
                "tags"
            }
        ));
    }

    println!("new_tag={}", new_tag);
    println!("old_tag={}", old_tag_str);
    println!("part={}", chosen.part());

    Ok(())
}
