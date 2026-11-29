use super::super::helpers;
use crate::pipeline;
use anodizer_core::config::{Config, CrateConfig};
use anodizer_core::log::{StageLogger, Verbosity};
use anyhow::{Result, bail};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Run `anodizer check config`: validate the resolved config and report
/// every problem it holds.
pub(crate) fn run(
    config_override: Option<&Path>,
    workspace: Option<&str>,
    publishers: &[String],
    strict: bool,
    verbose: bool,
    debug: bool,
    quiet: bool,
) -> Result<()> {
    let log = StageLogger::new("check", Verbosity::from_flags(quiet, verbose, debug));

    let path = pipeline::find_config_with_logger(config_override, Some(&log))?;
    log.verbose(&format!(
        "loading config from {}",
        anodizer_core::path_util::display_path(&path)
    ));
    let mut config = pipeline::load_config_logged(&path, &log)?;

    // The checkout the checks read (tags, manifests, the remote) is the one
    // holding the config, whichever directory the command was started from.
    let root = helpers::config_root(&path);
    helpers::infer_project_name(&mut config, &log, &root);
    // The release repository is checked as the pipeline would see it: a
    // token-only block is valid when the remote names the repository.
    helpers::auto_detect_github(&mut config, &log, false, &root)?;

    // The raw whole-file pass belongs to the no-flag form only: a
    // `--workspace` run validates the OVERLAID config below, so a sibling
    // workspace's error (out of this run's scope) never fails it.
    if workspace.is_none() {
        log.status("validating configuration");
        run_checks_in(&config, true, strict, &log, &root)?;
    }

    // Resolve the overlaid config ONCE when `--workspace` is given: both the
    // publisher-allowlist validation and the resolved-config check pass below
    // must see the SAME overlay, so building it twice would risk drift.
    let overlaid: Option<(&str, Config)> = match workspace {
        Some(ws_name) => {
            let ws = helpers::resolve_workspace(&config, ws_name)?;
            let mut resolved = config.clone();
            helpers::apply_workspace_overlay(&mut resolved, ws);
            Some((ws_name, resolved))
        }
        None => None,
    };

    // `--publishers` is a config-validation selector: each name must be a
    // publisher the active config actually enables, so the configured (not
    // merely the known) set is the minimum. Validate against the config the
    // pipeline would resolve for this invocation — overlaid when --workspace
    // is given — so a per-workspace publish block is honored.
    if !publishers.is_empty() {
        let publisher_config = overlaid
            .as_ref()
            .map(|(_, resolved)| resolved.clone())
            .unwrap_or_else(|| config.clone());
        let ctx = helpers::command_context(
            publisher_config,
            anodizer_core::context::ContextOptions::default(),
            &root,
        );
        // Return the raw validator message: the top-level error handler wraps
        // returned errors in `render_error`, so prefixing it here would double
        // the `Error` label.
        if let Err(msg) = anodizer_stage_publish::registry::validate_publisher_allowlist_configured(
            publishers, &ctx,
        ) {
            bail!("{msg}");
        }
    }

    // When --workspace is specified, validate the resolved (overlaid) config
    if let Some((ws_name, resolved)) = &overlaid {
        log.status(&format!(
            "validating resolved config for workspace '{}'",
            ws_name
        ));
        run_checks_in(resolved, true, strict, &log, &root)?;
    }

    Ok(())
}

/// Core validation logic. `check_env` controls whether env/tool checks are run
/// (so tests can skip them). `base_dir` is the on-disk root the Cargo
/// workspace membership guard ([`check_workspace_membership`]) reads from;
/// production callers pass the config's directory, tests pass a hermetic tempdir
/// (or a sentinel path with no `Cargo.toml`, which no-ops the guard).
#[cfg(test)]
pub fn run_checks(
    config: &Config,
    check_env: bool,
    log: &StageLogger,
    base_dir: &Path,
) -> Result<()> {
    run_checks_in(config, check_env, false, log, base_dir)
}

/// The validation behind `check config`. `check_env` runs the env and tool
/// checks; `base_dir` is the root the Cargo workspace membership guard reads
/// (the config's directory in production). Under `strict` (the global `--strict`) a
/// warning a strict run refuses is an error.
pub fn run_checks_in(
    config: &Config,
    check_env: bool,
    strict: bool,
    log: &StageLogger,
    base_dir: &Path,
) -> Result<()> {
    let mut errors: Vec<String> = vec![];
    let mut warnings: Vec<String> = vec![];

    let all_crate_names = flatten_crate_names(config);

    check_workspaces(config, &all_crate_names, &mut errors);
    check_top_level_crate_names(config, &mut errors);
    check_top_level_depends_on(config, &all_crate_names, &mut errors);
    check_cycles(config, &mut errors);
    check_top_level_tag_templates(config, &mut errors);
    check_copy_from(config, &mut errors);
    check_target_triples(config, &mut warnings);
    check_changelog(config, &mut warnings);
    check_root_release_without_crates(config, &mut warnings);
    check_announce_secret_exposure(config, &mut warnings);
    check_checksum_skip_conflicts(config, &mut warnings);
    check_crate_paths(config, &mut errors);
    check_cargo_layouts(config, base_dir, &mut errors);
    check_workspace_membership(config, base_dir, &all_crate_names, &mut errors);
    check_sign_artifact_filters(config, &mut warnings);
    check_sign_asset_name_templates(config, &mut warnings);
    check_sign_duplicate_outputs(config, &mut warnings);
    check_unpadded_sign_placeholders(config, &mut warnings);
    check_docker_sign_signature_templates(config, &mut warnings);
    check_checksum_algorithms(config, &mut warnings);
    check_shared_repository_latest(config, &mut warnings);
    check_shared_release_fields(config, base_dir, &mut errors);
    check_inherited_versions(config, base_dir, &mut warnings);
    check_entry_owners(config, &mut errors);
    check_crate_name_gates(config, base_dir, &mut warnings);
    check_untagged_crate_gates(config, base_dir, &mut warnings);
    check_source_format(config, &mut errors);
    check_sbom_configs(config, &mut errors);
    check_blob_configs(config, &mut errors);
    check_target_variant_calls(config, &mut errors);
    check_docker_platforms(config, &mut errors);
    check_upx_brute(config, strict, &mut warnings, &mut errors);

    if check_env {
        check_environment(config, &mut warnings);
    }

    report_results(log, &warnings, &errors)
}

/// Flatten the crate-name set across top-level crates and every workspace's
/// crates. The release engine topo-sorts using this flattened set, so
/// `depends_on` references can cross workspace boundaries at release time
/// (e.g. a workspace crate depending on a crate in another workspace). The
/// validator must mirror that resolution to avoid false positives.
fn flatten_crate_names(config: &Config) -> HashSet<&str> {
    config
        .crate_universe()
        .into_iter()
        .map(|c| c.name.as_str())
        .collect()
}

mod content;
mod sign;
mod structure;
mod tooling;

use content::*;
use sign::*;
use structure::*;
use tooling::*;

#[cfg(test)]
pub(crate) mod tests;

/// Emit warnings, then either log success or emit all errors and bail.
fn report_results(log: &StageLogger, warnings: &[String], errors: &[String]) -> Result<()> {
    for w in warnings {
        log.warn(w);
    }

    if errors.is_empty() {
        if crate::DEPRECATION_WARNINGS.load(std::sync::atomic::Ordering::Relaxed) > 0 {
            log.status("Config is valid, but uses deprecated properties.");
        } else {
            log.status("Config is valid.");
        }
        Ok(())
    } else {
        for e in errors {
            log.error(e);
        }
        bail!(
            "config validation failed with {}",
            anodizer_core::text::count_noun(errors.len(), "error", "errors")
        );
    }
}

/// DFS-based cycle detection. Returns the cycle path if one exists.
pub fn find_cycle(crates: &[CrateConfig]) -> Option<Vec<String>> {
    let name_to_idx: HashMap<&str, usize> = crates
        .iter()
        .enumerate()
        .map(|(i, c)| (c.name.as_str(), i))
        .collect();

    // Build adjacency list
    let mut adj: Vec<Vec<usize>> = vec![vec![]; crates.len()];
    for (i, c) in crates.iter().enumerate() {
        if let Some(deps) = &c.depends_on {
            for dep in deps {
                if let Some(&j) = name_to_idx.get(dep.as_str()) {
                    // i depends on j → edge j→i in "needs" direction, but cycle
                    // detection runs the other way: if i depends on j, j must be
                    // processed before i, so the edge i→j means "i needs j".
                    adj[i].push(j);
                }
            }
        }
    }

    // 0 = unvisited, 1 = in-stack (gray), 2 = done (black)
    let mut color = vec![0u8; crates.len()];
    let mut parent = vec![usize::MAX; crates.len()];

    for start in 0..crates.len() {
        if color[start] != 0 {
            continue;
        }
        // Iterative DFS
        let mut stack: Vec<(usize, usize)> = vec![(start, 0)]; // (node, adj_index)
        color[start] = 1;

        while let Some((node, adj_idx)) = stack.last_mut() {
            let node = *node;
            if *adj_idx < adj[node].len() {
                let next = adj[node][*adj_idx];
                *adj_idx += 1;
                match color[next] {
                    0 => {
                        color[next] = 1;
                        parent[next] = node;
                        stack.push((next, 0));
                    }
                    1 => {
                        // Back edge → cycle found; reconstruct path
                        let mut cycle = vec![crates[next].name.clone()];
                        let mut cur = node;
                        while cur != next {
                            cycle.push(crates[cur].name.clone());
                            cur = parent[cur];
                            if cur == usize::MAX {
                                break;
                            }
                        }
                        cycle.push(crates[next].name.clone());
                        cycle.reverse();
                        return Some(cycle);
                    }
                    _ => {} // already done
                }
            } else {
                color[node] = 2;
                stack.pop();
            }
        }
    }
    None
}

/// Validate that a tag_template contains a Version placeholder.
/// `context` is a human-readable prefix for the error message (e.g. "crate 'foo'" or
/// "workspace 'ws': crate 'bar'").
fn validate_tag_template(tag_template: &str, context: &str, errors: &mut Vec<String>) {
    if !tag_template.is_empty() && !anodizer_core::git::has_version_placeholder(tag_template) {
        errors.push(format!(
            "{}: tag_template '{}' must contain '{{{{ .Version }}}}' or '{{{{ Version }}}}' \
             (e.g. 'v{{{{ .Version }}}}' or 'myapp-v{{{{ Version }}}}')",
            context, tag_template
        ));
    }
}

// Tests
