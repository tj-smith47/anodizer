//! The per-platform package names an optional-deps entry can publish, read
//! from the config alone, for the npm burn probe of `tag rollback`.

use std::collections::BTreeSet;

use anodizer_core::build_plan::crate_build_target_entries;
use anodizer_core::config::NpmConfig;

use super::manifest::npm_triple;
use super::optional_deps::{
    PlatformNaming, default_platform_name, resolve_bin, resolve_metapackage,
};
use super::platform_render::{PLATFORM_NAME_VARS, render_platform_name};

/// Every per-platform package an optional-deps entry can publish for
/// `crate_name`, read from the config alone: the name of each configured
/// target of the crates the entry packs (`ids:`, else every crate), narrowed
/// by `targets:`. A build's `skip` is not read, so the set holds every name a
/// run of this config could publish; a name no run published answers 404 and
/// reads as clean.
///
/// A `platform_name_template` is rendered per target with the variables
/// [`render_platform_name`] seeds for it (the target's `Os` / `Arch` /
/// `Target` / `Abi` and variant variables, `NpmOs` / `NpmCpu` / `NpmLibc`),
/// once with the baseline amd64 level and once with `amd64_variant` when it
/// is set, so a name reading `Amd64` is covered either way.
///
/// An entry with no `scope` and no `platform_name_template` publishes no
/// per-platform package (`generate_layout_in` refuses it before any publish),
/// so its set is empty.
///
/// `Err` names why the set cannot be known without a release run: a
/// `platform_name_template` that reads a variable outside
/// [`PLATFORM_NAME_VARS`] anywhere (a bare name, a `default` operand, an `if`
/// condition) or calls one of [`RUN_STATE_FUNCTIONS`], or a templated scope,
/// metapackage or `bin`.
pub(super) fn static_platform_names(
    config: &anodizer_core::config::Config,
    cfg: &NpmConfig,
    crate_name: &str,
) -> std::result::Result<BTreeSet<String>, String> {
    let template = cfg
        .platform_name_template
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty());
    let scope = cfg
        .scope
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/'));
    let naming = match (template, scope) {
        (Some(template), scope) => PlatformNaming::Template { template, scope },
        (None, Some(scope)) => PlatformNaming::Default { scope },
        (None, None) => return Ok(BTreeSet::new()),
    };
    let metapackage = resolve_metapackage(cfg, crate_name);
    let bin = resolve_bin(cfg, metapackage);
    let named_by_default = matches!(naming, PlatformNaming::Default { .. });
    if scope.is_some_and(|s| s.contains("{{"))
        || (named_by_default && [metapackage, bin].iter().any(|s| s.contains("{{")))
    {
        return Err("its scope, metapackage or bin is a template expression".to_string());
    }
    // Only the per-target variables render the same outside the release run
    // that named the package; any other variable, read anywhere in the
    // template (a `default` operand, an `if` condition), and a function that
    // reads the environment, a file or the clock, render from the process
    // that asks.
    if let PlatformNaming::Template { template, .. } = naming {
        let read = run_scope_reads(template)?;
        if !read.is_empty() {
            return Err(format!(
                "its platform_name_template reads {}, which only a release run provides",
                anodizer_core::text::bracketed(&read)
            ));
        }
    }
    let tuned_amd64 = cfg.amd64_variant.map(|v| v.as_str());
    let no_run_vars = anodizer_core::template::TemplateVars::new();
    let default_targets = config.effective_default_targets();
    let mut names = BTreeSet::new();
    for c in config.crate_universe() {
        if let Some(ids) = cfg.ids.as_ref()
            && !ids.iter().any(|id| id == &c.name)
        {
            continue;
        }
        for entry in crate_build_target_entries(c, &default_targets, |_| false) {
            for t in &entry.targets {
                if !crate::publisher_helpers::target_in_allowlist(cfg.targets.as_ref(), t) {
                    continue;
                }
                let Some(triple) = npm_triple(t) else {
                    continue;
                };
                match naming {
                    PlatformNaming::Template { template, scope } => {
                        for amd64 in [None, tuned_amd64] {
                            let name = render_platform_name(
                                &no_run_vars,
                                template,
                                scope,
                                t,
                                amd64,
                                &triple,
                            )
                            .map_err(|e| unrenderable_name_template(&e))?;
                            names.insert(name);
                        }
                    }
                    PlatformNaming::Default { scope } => {
                        let name = default_platform_name(scope, bin, &triple, cfg.libc_aware)
                            .map_err(|e| format!("{e:#}"))?;
                        names.insert(name);
                    }
                }
            }
        }
    }
    Ok(names)
}

/// Functions whose answer comes from the process that renders: the
/// environment, a file or the clock.
pub(super) const RUN_STATE_FUNCTIONS: &[&str] = &[
    "envOrDefault",
    "isEnvSet",
    "readFile",
    "mustReadFile",
    "time",
    "now_format",
];

/// The names `template` reads that [`PLATFORM_NAME_VARS`] does not hold, and
/// the [`RUN_STATE_FUNCTIONS`] it calls, in the order first read.
fn run_scope_reads(template: &str) -> std::result::Result<Vec<String>, String> {
    let variables = anodizer_core::template::template_variables(template)
        .map_err(|e| unrenderable_name_template(&e))?;
    let mut read: Vec<String> = anodizer_core::template::root_variables(template)
        .into_iter()
        .filter(|n| {
            (variables.contains(n) && !PLATFORM_NAME_VARS.contains(&n.as_str()))
                || RUN_STATE_FUNCTIONS.contains(&n.as_str())
        })
        .collect();
    let unlisted: Vec<String> = variables
        .into_iter()
        .filter(|v| !PLATFORM_NAME_VARS.contains(&v.as_str()) && !read.contains(v))
        .collect();
    read.extend(unlisted);
    Ok(read)
}

/// Why a `platform_name_template` does not render outside a release run, on
/// one line: the variable the engine could not find (`reads [Version], …`),
/// else the first line of the render error, whose later lines are the
/// engine's source excerpt.
fn unrenderable_name_template(e: &anyhow::Error) -> String {
    let text = format!("{e:#}");
    match text
        .split("Variable `")
        .nth(1)
        .and_then(|rest| rest.split('`').next())
    {
        Some(var) => format!(
            "its platform_name_template reads {}, which only a release run provides",
            anodizer_core::text::bracketed(&[var])
        ),
        None => format!(
            "its platform_name_template does not render outside a release run: {}",
            text.lines().next().unwrap_or_default()
        ),
    }
}
