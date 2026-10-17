use super::*;

/// Decide whether the pre-flight publisher-state check should run.
///
/// Encodes the gating rules so they can be unit-tested without dragging
/// the entire pipeline up. The rules are:
///
/// - `--snapshot` / `--dry-run` / `--split` skip → no upstream side effects.
/// - `publish` in `skip` → caller opted out of one-way doors.
/// - otherwise → true. `--publish-only` runs it like a regular release: it
///   is the one mode that actually crosses the one-way doors, and the
///   probes (whoami / duplicate-version / moderation-queue / open-PR /
///   endpoint reachability) are read-only and cost seconds — the
///   config-derived env preflight has already validated the credentials
///   they use by the time this fires.
///
/// `--announce-only` and `--publish-only` are not parameters: both run the
/// engine, under a narrower scope.
pub(crate) fn should_run_preflight(
    snapshot: bool,
    dry_run: bool,
    split: bool,
    preflight_skipped: bool,
) -> bool {
    !snapshot && !dry_run && !split && !preflight_skipped
}

/// `--prepare`: runs local build/archive/sign/checksum/sbom stages but skips
/// everything that reaches upstream — the shared
/// [`anodizer_core::stages::UPSTREAM_STAGES`] classification (release,
/// docker build/push + signature push, blob, publish, snapcraft upload,
/// announce, post-publish verification), so the publish-nothing contract
/// cannot drift from the set the determinism harness also derives from.
/// Idempotent — won't duplicate stages already present in `skip`.
///
/// Composition with `--snapshot`: well-defined — `--prepare --snapshot` emits
/// snapshot-prefixed artifacts (`Version`/`Tag` derived from
/// `<version>-SNAPSHOT-<shortcommit>`, no tag required) without publishing.
/// Useful for generating pre-release archives in PR CI without needing a real
/// tag or release. `--prepare` without `--snapshot` requires a real tag.
pub(crate) fn apply_prepare_mode_to_skip(skip: &mut Vec<String>) {
    for &stage in anodizer_core::stages::UPSTREAM_STAGES {
        if !skip.iter().any(|s| s == stage) {
            skip.push(stage.to_string());
        }
    }
}

/// Installs the pre-submitter verify-release gate onto `ctx.verify_gate`.
/// Extracted to a named function (rather than an inline closure at the call
/// site) so the wiring, beside [`anodizer_stage_verify_release::run_asset_gate`]'s
/// own behavior (unit-tested directly in that crate), has its own
/// falsifiable test: deleting the call to this function, or swapping it for
/// a decoy, must fail a test rather than silently pass the whole tree.
pub(crate) fn install_verify_gate(ctx: &mut Context) {
    ctx.verify_gate = Some(std::sync::Arc::new(|ctx: &mut Context| {
        anodizer_stage_verify_release::run_asset_gate(ctx)
    }));
}

/// `--strict` and `--allow-nondeterministic` are mutually exclusive: strict
/// mode forbids the determinism stage from suppressing findings, the
/// allowlist's whole purpose is to suppress one. clap can't express this
/// directly (--strict lives on the top-level Cli struct and the allowlist on
/// the Release variant), so the check runs here.
pub(crate) fn validate_strict_vs_allowlist(opts: &ReleaseOpts) -> Result<()> {
    if opts.strict && !opts.allow_nondeterministic.is_empty() {
        anyhow::bail!(
            "--strict and --allow-nondeterministic are mutually exclusive (drop --strict if a runtime exemption is required)"
        );
    }
    Ok(())
}

/// Apply the workspace overlay (explicit `--workspace`, or inferred from the
/// `--crate` selection when it resolves into a single workspace). Returns the
/// list of workspace-level skip stages to merge later. Delegates to the
/// shared [`helpers::apply_workspace_scope`] so `release`, `build`, and every
/// other crate-selecting command scope and validate identically.
pub(crate) fn apply_workspace_overlay_for_opts(
    config: &mut Config,
    opts: &ReleaseOpts,
    log: &StageLogger,
) -> Result<Vec<String>> {
    helpers::apply_workspace_scope(config, opts.workspace.as_deref(), &opts.crate_names, log)
}

/// Warn once per entry of a workspace's `skip:` list that a run with no
/// workspace overlay cannot apply to that workspace's crates alone. An entry
/// every workspace lists is in the run's `--skip`
/// ([`Config::workspace_skip_shared`]). Otherwise a stage that acts on every
/// crate at once reads only the run's `--skip`, and when the crates share
/// one tag the publish and announce stages run once for all of them; the
/// release stage reads each crate's workspace in every mode.
pub(crate) fn warn_workspace_skips_not_applied_per_crate(config: &Config, log: &StageLogger) {
    let shared = config.workspace_skip_shared();
    let separately = config.crates_tag_separately();
    for ws in config.workspaces.iter().flatten() {
        for token in ws.skip.iter().filter(|t| !shared.contains(t)) {
            let why = if !anodizer_core::context::workspace_skip_applies_per_crate(token) {
                format!("{token} acts on every crate at once")
            } else if !separately && !["release", "github-release"].contains(&token.as_str()) {
                format!("the crates share one tag, so {token} runs once for all of them")
            } else {
                continue;
            };
            log.warn(&format!(
                "workspace '{}' skips {token}, which a run without --workspace applies to \
                 no crate: {why}; run `anodizer release --workspace {}` to skip it",
                ws.name, ws.name
            ));
        }
    }
}

/// Apply CLI overrides that mutate `config.release` (draft / header / footer
/// and their `_tmpl` variants). `*_tmpl` flags override their plain
/// counterparts; the template stage renders the content later.
pub(crate) fn apply_release_meta_overrides(config: &mut Config, opts: &ReleaseOpts) -> Result<()> {
    if opts.draft {
        let release = config.release.get_or_insert_with(Default::default);
        release.draft = Some(true);
    }
    if let Some(ref header_path) = opts.release_header {
        let header_content = std::fs::read_to_string(header_path).with_context(|| {
            format!(
                "failed to read release header file: {}",
                header_path.display()
            )
        })?;
        let release = config.release.get_or_insert_with(Default::default);
        release.header = Some(anodizer_core::config::ContentSource::Inline(header_content));
    }
    if let Some(ref header_tmpl_path) = opts.release_header_tmpl {
        let raw = std::fs::read_to_string(header_tmpl_path).with_context(|| {
            format!(
                "failed to read release header template file: {}",
                header_tmpl_path.display()
            )
        })?;
        let release = config.release.get_or_insert_with(Default::default);
        release.header = Some(anodizer_core::config::ContentSource::Inline(raw));
    }
    if let Some(ref footer_path) = opts.release_footer {
        let footer_content = std::fs::read_to_string(footer_path).with_context(|| {
            format!(
                "failed to read release footer file: {}",
                footer_path.display()
            )
        })?;
        let release = config.release.get_or_insert_with(Default::default);
        release.footer = Some(anodizer_core::config::ContentSource::Inline(footer_content));
    }
    if let Some(ref footer_tmpl_path) = opts.release_footer_tmpl {
        let raw = std::fs::read_to_string(footer_tmpl_path).with_context(|| {
            format!(
                "failed to read release footer template file: {}",
                footer_tmpl_path.display()
            )
        })?;
        let release = config.release.get_or_insert_with(Default::default);
        release.footer = Some(anodizer_core::config::ContentSource::Inline(raw));
    }
    Ok(())
}

/// The files a run writes into `dist/` before any stage produces an
/// artifact: the effective config (`config.yaml`, every run), the rendered
/// `--release-notes-tmpl` (`release-notes.md`, only with that flag) and the
/// `--split` worker matrix (`matrix.json`, only with `--split`). A failed run
/// leaves exactly these behind, so their presence is not the population the
/// dist gate refuses to build over. Because only the first is unconditional,
/// the gate deletes all three once it passes rather than trusting the next run
/// to overwrite them — otherwise a `matrix.json` from an earlier `--split`
/// outlives the split that wrote it and a later `--merge` reconciles against a
/// worker set that no longer exists.
pub(crate) const RUN_BOOKKEEPING_FILES: &[&str] = &[
    anodizer_core::dist::CONFIG_YAML,
    anodizer_core::dist::RELEASE_NOTES_MD,
    anodizer_core::dist::MATRIX_JSON,
];

/// The files a run's record directory (`run-<tag>/`) is kept for.
const RUN_RECORD_FILES: &[&str] = &[
    anodizer_core::dist::REPORT_JSON,
    anodizer_core::dist::ROLLBACK_JSON,
    anodizer_core::dist::SUMMARY_JSON,
];

/// Whether `entry` is a run's record directory (`run-<tag>/`) whose records
/// a later run may read. `run-local/` is the id a run with no git
/// information falls back to, so its records belong to no release.
fn is_run_dir(entry: &std::fs::DirEntry) -> bool {
    let name = entry.file_name();
    let name = name.to_string_lossy();
    entry.file_type().is_ok_and(|t| t.is_dir())
        && name.starts_with(anodizer_core::dist::RUN_DIR_PREFIX)
        && name
            != format!(
                "{}{}",
                anodizer_core::dist::RUN_DIR_PREFIX,
                anodizer_stage_publish::NO_GIT_RUN_ID
            )
}

/// Empty `dist`, keeping each run's records: `dist/run-<tag>/{report,rollback,summary}.json`,
/// and `dist/<crate>/run-<tag>/…` in a per-crate workspace.
///
/// Those records are the only account of what an earlier run published. A
/// re-run after a failure is started with `--clean`, and it uploads only
/// what the failed run left missing, so without the earlier record
/// `anodizer tag rollback` would withdraw a part of the release and leave
/// the rest live. Anything else inside a run directory is produced output
/// and goes with the rest of `dist`; a run directory holding no record goes
/// too.
fn clean_dist_keeping_run_records(dist: &Path) -> Result<()> {
    fn remove(entry: &std::fs::DirEntry) -> std::io::Result<()> {
        if entry.file_type()?.is_dir() {
            std::fs::remove_dir_all(entry.path())
        } else {
            std::fs::remove_file(entry.path())
        }
    }

    /// Strip a run directory down to its record files; `false` when none
    /// was there and the directory was removed.
    fn keep_run_records(run_dir: &std::fs::DirEntry) -> std::io::Result<bool> {
        let mut kept = false;
        for child in std::fs::read_dir(run_dir.path())? {
            let child = child?;
            let is_record = child.file_type()?.is_file()
                && RUN_RECORD_FILES
                    .iter()
                    .any(|f| child.file_name() == std::ffi::OsStr::new(f));
            if is_record {
                kept = true;
            } else {
                remove(&child)?;
            }
        }
        if !kept {
            std::fs::remove_dir(run_dir.path())?;
        }
        Ok(kept)
    }

    let mut kept_any = false;
    for entry in std::fs::read_dir(dist)? {
        let entry = entry?;
        if is_run_dir(&entry) {
            kept_any |= keep_run_records(&entry)?;
            continue;
        }
        if !entry.file_type()?.is_dir() {
            remove(&entry)?;
            continue;
        }
        let mut kept_here = false;
        for child in std::fs::read_dir(entry.path())? {
            let child = child?;
            if is_run_dir(&child) {
                kept_here |= keep_run_records(&child)?;
            } else {
                remove(&child)?;
            }
        }
        if kept_here {
            kept_any = true;
        } else {
            std::fs::remove_dir(entry.path())?;
        }
    }
    if !kept_any {
        std::fs::remove_dir(dist)?;
    }
    Ok(())
}

/// Enforce the dist directory state: `--clean` empties it, keeping the run
/// records (logs in dry-run); otherwise a dist holding anything beyond the run's own bookkeeping
/// ([`RUN_BOOKKEEPING_FILES`]) is a hard error, and the bookkeeping a previous
/// run left is removed so this run starts from only what it writes itself.
/// `--merge` / `--publish-only` skip the non-empty check because each of
/// those modes requires preserved dist content.
pub(crate) fn enforce_dist_state(
    config: &Config,
    opts: &ReleaseOpts,
    log: &StageLogger,
) -> Result<()> {
    if opts.clean && !opts.dry_run {
        let dist = &config.dist;
        if dist.exists() {
            clean_dist_keeping_run_records(dist)?;
        }
    } else if opts.clean && opts.dry_run {
        log.status("(dry-run) would clean dist directory");
    }

    if !opts.clean && !opts.merge && !opts.publish_only && !opts.announce_only {
        let dist = &config.dist;
        if let Some(populated) = dist_population(dist) {
            return Err(anodizer_core::error_class::deterministic_msg(format!(
                "dist directory '{}' is not empty (holds '{populated}'); use --clean to remove it first",
                dist.display()
            )));
        }
        clear_stale_bookkeeping(dist, opts.dry_run, log)?;
    }
    Ok(())
}

/// Drop the [`RUN_BOOKKEEPING_FILES`] a previous run left in `dist`, so the
/// only ones present afterwards are the ones this run writes.
fn clear_stale_bookkeeping(dist: &Path, dry_run: bool, log: &StageLogger) -> Result<()> {
    for name in RUN_BOOKKEEPING_FILES {
        let path = dist.join(name);
        if !path.is_file() {
            continue;
        }
        if dry_run {
            log.status(&format!("(dry-run) would remove stale {name}"));
        } else {
            std::fs::remove_file(&path)
                .with_context(|| format!("remove stale {}", path.display()))?;
        }
    }
    Ok(())
}

/// The first FILE under `dist` that is neither one of the run's own
/// [`RUN_BOOKKEEPING_FILES`] nor a split shard's own `context.json`, as a
/// `dist`-relative path; `None` when nothing else is there.
///
/// Both exemptions are anchored to the depth the run writes them at: the
/// bookkeeping files at the root of `dist`, a shard's `context.json`
/// directly inside its own `dist/<shard>/`. A stage artifact that happens
/// to share one of those names deeper in the tree — `dist/<shard>/config.yaml`
/// — is population like any other file, and a gate that excused it would
/// silently build over it.
///
/// Directories are never population in themselves. A `--split` run creates
/// `dist/<shard>/` before any stage produces an artifact, so a run refused
/// after that point would otherwise be unable to retry without `--clean`; the
/// shard directory only counts once it holds something the retry would
/// overwrite.
fn dist_population(dist: &Path) -> Option<String> {
    fn walk(dir: &Path, prefix: &Path, depth: usize, found: &mut Vec<String>) {
        let Ok(entries) = dir.read_dir() else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = prefix.join(&name);
            if entry.path().is_dir() {
                walk(&entry.path(), &rel, depth + 1, found);
                continue;
            }
            let run_bookkeeping = depth == 0 && RUN_BOOKKEEPING_FILES.contains(&name.as_str());
            let shard_context = depth == 1 && name == anodizer_core::dist::CONTEXT_JSON;
            if !run_bookkeeping && !shard_context {
                found.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }

    let mut found = Vec::new();
    walk(dist, Path::new(""), 0, &mut found);
    // Sorted so the named entry is stable across runs rather than whatever
    // the filesystem returned first.
    found.sort();
    found.into_iter().next()
}
/// Read the `--release-notes-tmpl` file (when set) so its content can be
/// rendered post-`populate_*_vars`. `--release-notes-tmpl` overrides
/// `--release-notes`.
pub(crate) fn read_release_notes_template(opts: &ReleaseOpts) -> Result<Option<(PathBuf, String)>> {
    if let Some(ref tmpl_path) = opts.release_notes_tmpl {
        let content = std::fs::read_to_string(tmpl_path).with_context(|| {
            format!(
                "failed to read release notes template: {}",
                tmpl_path.display()
            )
        })?;
        Ok(Some((tmpl_path.clone(), content)))
    } else {
        Ok(None)
    }
}

/// Resolve the `--simulate-failure` list. The flag is test-only and gated by
/// `ANODIZE_TEST_HARNESS=1`; production releases that accidentally set the
/// flag get a hard error so the flag cannot be weaponized.
pub(crate) fn resolve_simulate_failure(simulate: &mut Vec<String>) -> Result<Vec<String>> {
    if std::env::var("ANODIZE_TEST_HARNESS").as_deref() == Ok("1") {
        Ok(std::mem::take(simulate))
    } else if !simulate.is_empty() {
        anyhow::bail!(
            "--simulate-failure requires ANODIZE_TEST_HARNESS=1 (test-harness gated flag)"
        );
    } else {
        Ok(Vec::new())
    }
}

/// Translate `--allow-nondeterministic name=reason` (repeatable) into
/// `(name, reason)` tuples. Empty reasons are rejected so the run summary
/// always carries a human-readable justification.
pub(crate) fn parse_allow_nondeterministic(entries: &[String]) -> Result<Vec<(String, String)>> {
    entries
        .iter()
        .map(|s| {
            let (name, reason) = s.split_once('=').ok_or_else(|| {
                anyhow::anyhow!("--allow-nondeterministic must be NAME=REASON, got: {}", s)
            })?;
            if reason.trim().is_empty() {
                anyhow::bail!("--allow-nondeterministic reason cannot be empty for: {}", s);
            }
            Ok::<_, anyhow::Error>((name.to_string(), reason.to_string()))
        })
        .collect()
}

/// Resolve `project_root` for [`ContextOptions::project_root`].
///
/// Precedence:
///   1. The parent directory of the resolved config file (authoritative
///      — the operator may have invoked anodizer from a subdirectory
///      with `--config=../anodizer.yaml`).
///   2. Process CWD (`current_dir`), as a fallback when the config path
///      lacks a parent component (e.g. a bare filename in `/`).
///
/// Both branches canonicalize when possible so downstream consumers that
/// join repo-relative paths (snapcraft icons, extra-file globs, ...) hit
/// the real tree even when called from a symlinked checkout.
///
/// When the CWD fallback fires (bare-filename `--config=anodizer.yaml`)
/// and `log` is `Some`, a warn is emitted because the resulting CWD
/// anchor is almost certainly NOT what the operator meant when they
/// passed a bare filename: repo-relative file lookups (snapcraft icon
/// resolution, extra-file globs, etc.) will all hit the process CWD
/// rather than the repo root. A warn rather than a bail, because
/// legitimate workflows do invoke anodizer with CWD == project root and
/// a bare filename; the warn lets a misconfiguration become visible
/// without breaking the working case.
pub(crate) fn resolve_project_root(
    config_path: &std::path::Path,
    log: Option<&StageLogger>,
) -> Option<PathBuf> {
    let from_parent = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(std::path::Path::to_path_buf);
    let candidate = match from_parent {
        Some(p) => p,
        None => {
            let cwd = std::env::current_dir().ok()?;
            if let Some(log) = log {
                log.warn(&format!(
                    "project_root falling back to CWD `{}` because --config=`{}` is a bare filename",
                    cwd.display(),
                    config_path.display()
                ));
                log.warn(
                    "repo-relative file lookups (snapcraft icons, extra-file globs, ...) \
                     will resolve against the process CWD — pass --config with a parent \
                     directory (e.g. `--config=./anodizer.yaml`) if this is incorrect",
                );
            }
            cwd
        }
    };
    Some(std::fs::canonicalize(&candidate).unwrap_or(candidate))
}

/// Resolve `--host-targets` into `opts.targets` against the detected host
/// triple. Thin wrapper over [`apply_host_targets_filter`] that supplies the
/// real host via `rustc -vV`; the filter itself is host-injectable so its
/// per-config-mode behaviour can be unit-tested deterministically.
pub(crate) fn resolve_host_targets(
    opts: &mut ReleaseOpts,
    config: &Config,
    selected_crates: &[String],
    log: &StageLogger,
) -> Result<()> {
    let host = anodizer_core::partial::resolve_host_target()
        .context("--host-targets: failed to detect the host target triple")?;
    apply_host_targets_filter(opts, config, selected_crates, &host, log)
}

/// Partition the configured target union for `selected_crates` into the
/// host-buildable subset and write it to `opts.targets`.
///
/// Collects the union (honoring per-build `targets`, `defaults.targets`, and
/// `builds.ignore` exactly as the build stage does — so every config mode,
/// single-crate / workspace-lockstep / workspace-per-crate, resolves the same
/// list the builds will), partitions it via
/// [`anodizer_core::partial::host_buildable_targets`] against `host`, logs the
/// skipped set once, and feeds the kept set through the existing
/// `PartialTarget::Targets` intersection filter.
///
/// Hard-errors when the host can build NONE of the configured targets
/// (e.g. an apple-darwin-only config on a Linux host): proceeding would
/// emit an empty snapshot that breaks the downstream archive / checksum
/// stages, so the operator is told which native host each skipped group
/// requires (a macOS host for apple targets, a Windows host for
/// windows-msvc) rather than a hardcoded single remedy.
pub(crate) fn apply_host_targets_filter(
    opts: &mut ReleaseOpts,
    config: &Config,
    selected_crates: &[String],
    host: &str,
    log: &StageLogger,
) -> Result<()> {
    let configured = helpers::collect_build_targets(config, selected_crates);

    // A config with no build targets at all has nothing to filter; leave
    // `opts.targets` untouched so downstream stages handle the no-build case
    // (e.g. lib-only crates) exactly as they would without --host-targets.
    if configured.is_empty() {
        return Ok(());
    }

    let (kept, skipped) = anodizer_core::partial::host_buildable_targets(host, &configured);

    if let Some(msg) = anodizer_core::partial::host_targets_skip_message(host, &skipped) {
        log.warn(&msg);
    }

    if kept.is_empty() {
        // Every configured target was skipped — name the native host each
        // group needs (reusing the grouped skip clauses) rather than a
        // hardcoded macOS remedy, which would mislead a windows-msvc-only
        // config skipped purely for lack of a Windows host.
        let reasons = anodizer_core::partial::host_targets_skip_reasons(host, &skipped);
        anyhow::bail!(
            "--host-targets: {} on this host \
             ({}); all require a different native host: {}. Adjust build.targets, or run on \
             a host that satisfies the constraint above.",
            if configured.len() == 1 {
                "the one configured target cannot be built".to_string()
            } else {
                format!(
                    "none of the {} configured targets can be built",
                    configured.len()
                )
            },
            host,
            reasons,
        );
    }

    opts.targets = Some(kept);
    Ok(())
}

/// Assemble the [`ContextOptions`] from parsed flags + derived state.
/// `resume_release` auto-enables under `--publish-only` so the publish
/// pipeline's `ReleaseStage` and `github-release` publisher target the same
/// tag without tripping the leftover-asset bail.
///
/// `project_root` resolves from the parent directory of the resolved
/// config file when available, falling back to the process CWD. The
/// resolved config path is authoritative because the operator may have
/// invoked anodizer from a subdirectory with `--config=../anodizer.yaml`;
/// CWD alone would point repo-relative consumers at the wrong tree.
/// Stage modules that need to read repo-relative files (snapcraft
/// icons, extra-file globs, the cargo publisher's `target/`
/// resolution, ...) consume this via `ctx.options.project_root`.
pub(crate) fn build_context_options(
    opts: &ReleaseOpts,
    skip_stages: Vec<String>,
    selected_sorted: Vec<String>,
    simulate_failure_publishers: Vec<String>,
    runtime_nondeterministic_allowlist: Vec<(String, String)>,
    project_root: Option<PathBuf>,
    changelog_aggregate_set: Option<Vec<anodizer_core::config::CrateConfig>>,
) -> ContextOptions {
    ContextOptions {
        snapshot: opts.snapshot,
        nightly: opts.nightly,
        dry_run: opts.dry_run,
        quiet: opts.quiet,
        verbose: opts.verbose,
        debug: opts.debug,
        skip_stages,
        selected_crates: selected_sorted,
        token: opts.token.clone(),
        parallelism: opts.parallelism,
        single_target: opts.single_target.clone(),
        release_notes_path: opts.release_notes.clone(),
        release_notes_template: None,
        fail_fast: opts.fail_fast,
        partial_target: opts
            .targets
            .clone()
            .map(anodizer_core::partial::PartialTarget::Targets),
        merge: opts.merge,
        publish_only: opts.publish_only,
        project_root,
        strict: opts.strict,
        resume_release: opts.resume_release || opts.publish_only,
        replace_existing_artifacts: opts.replace_existing,
        skip_post_publish_poll: opts.no_post_publish_poll,
        gate_submitter: if opts.no_gate_submitter {
            Some(false)
        } else {
            None
        },
        simulate_failure_publishers,
        show_skipped: opts.show_skipped,
        runtime_nondeterministic_allowlist,
        summary_json_path: opts.summary_json.clone(),
        allow_ai_failure: opts.allow_ai_failure,
        // The full release pipeline has no `--from`; changelog range starts
        // are auto-discovered per crate. Only `anodizer changelog --from`
        // sets this.
        changelog_from: None,
        // The full release pipeline never spans full history; each crate's
        // notes bound at its previous tag. Only `anodizer changelog ..` opts in.
        changelog_full_history: false,
        // The full release pipeline bounds each crate's notes at its previous
        // tag, reading to HEAD; only the standalone `changelog <from>..<to>`
        // command sets an explicit upper bound.
        changelog_to: None,
        // The release pipeline is NOT a local preview: its tag-at-HEAD,
        // dirty-tree, snapshot-gate, and github-native guards must all stay
        // intact. Only the standalone `changelog --format release-notes`
        // command sets this true.
        changelog_preview: false,
        observe: false,
        notify: false,
        allow_snapshot_publish: opts.allow_snapshot_publish,
        publisher_allowlist: opts.publishers.clone(),
        changelog_aggregate_set,
    }
}
