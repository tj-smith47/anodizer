//! The one reader of a config entry's `skip:`, `skip_upload:` and `if:`
//! gates.
//!
//! Requirement derivation (preflight), the publish dispatcher's
//! "every entry is inactive" check and the publish-time decision all read an
//! entry's gates here, in the same scope, so an entry planned as active is the
//! entry that publishes, for the same crates.
//!
//! - [`entry_gate`]: one entry under one crate's scope (or the scope in
//!   effect), with the gate that turned it off.
//! - [`top_level_entry_gate`]: a top-level entry whose `ids:` can select
//!   several crates, read under each crate it selects.
//! - [`artifact_gate`]: a build-stage entry read under the crate of one
//!   artifact it handles, [`artifact_flag`] for a positive flag
//!   (`upx.enabled`) and [`artifact_gate_with`] for a gate of its own shape.

use crate::config::StringOrBool;
use crate::context::Context;
use anyhow::{Context as _, Result};

/// What an entry's gates decide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateVerdict {
    /// Every gate lets the entry through.
    Active,
    /// `skip:` rendered truthy.
    Skip,
    /// `skip_upload:` rendered truthy, or `auto` on a prerelease.
    SkipUpload,
    /// `if:` rendered falsy.
    IfFalsy,
    /// A positive flag (`upx[i].enabled`) rendered falsy.
    Disabled,
}

impl GateVerdict {
    /// Whether the entry runs.
    pub fn is_active(self) -> bool {
        self == GateVerdict::Active
    }

    /// The reason a skip line names for an entry this verdict turned off.
    pub fn reason(self) -> &'static str {
        match self {
            GateVerdict::Active => "every gate lets it through",
            GateVerdict::Skip => "`skip` condition evaluated truthy",
            GateVerdict::SkipUpload => "skip_upload is set",
            GateVerdict::IfFalsy => "`if` condition evaluated falsy",
            GateVerdict::Disabled => "`enabled` evaluated falsy",
        }
    }

    /// The skip line for `label` (`artifactory entry 'art'`), read under
    /// `crate_name` when the gate was read per crate: `skipped artifactory
    /// entry 'art' for crate 'core' — `if` condition evaluated falsy`.
    pub fn skip_line(self, label: &str, crate_name: Option<&str>) -> String {
        let what = match self {
            GateVerdict::SkipUpload => format!("{label} upload"),
            _ => label.to_string(),
        };
        match crate_name {
            Some(c) => format!("skipped {what} for crate '{c}' — {}", self.reason()),
            None => format!("skipped {what} — {}", self.reason()),
        }
    }
}

/// The label a skip line and the run's Summary name a config entry by: the
/// entry's config key with its index, the spelling its time-limit key uses
/// (`dmgs[0]`, `notarize.macos[1]`, `signs[0]`).
pub fn entry_key(list: &str, index: usize) -> String {
    format!("{list}[{index}]")
}

/// Report that `label`'s templated `skip` turned it off for `crate_name`,
/// when a build stage reads its gate once per crate: the line
/// `skipped <label> for crate '<crate>' — \`skip\` condition evaluated
/// truthy` printed once per run ([`Context::report_skip_once`]), and the
/// skip recorded under `stage` for the run's end-of-pipeline summary
/// ([`Context::remember_skip`]). `label` is an [`entry_key`], or the block's
/// key for a single block (`checksum`).
pub fn report_crate_skip(
    ctx: &Context,
    log: &crate::log::StageLogger,
    stage: &str,
    label: &str,
    crate_name: &str,
) {
    report_crate_gate(ctx, log, stage, label, crate_name, GateVerdict::Skip);
}

/// [`report_crate_skip`] for any verdict that turned the entry off, so an
/// `if:` that renders falsy for one crate is reported the same way:
/// `skipped dmgs[0] for crate 'core' — \`if\` condition evaluated falsy`.
pub fn report_crate_gate(
    ctx: &Context,
    log: &crate::log::StageLogger,
    stage: &str,
    label: &str,
    crate_name: &str,
    verdict: GateVerdict,
) {
    ctx.report_skip_once(log, &verdict.skip_line(label, Some(crate_name)));
    ctx.remember_skip(
        stage,
        &format!("{label} for crate '{crate_name}'"),
        verdict.reason(),
    );
}

/// Read a build-stage entry's `skip` and then its `if` for `crate_name`,
/// each rendered with `render`, and report the first that turns the entry
/// off through [`report_crate_gate`]. Returns whether the entry runs.
///
/// Every stage that reads a per-crate entry's `skip` and `if` reads them
/// here, so an entry whose `skip` renders truthy and whose `if` renders
/// falsy is reported as skipped by its `skip` in every stage, the order
/// [`entry_gate`] reads them in.
///
/// # Errors
///
/// A gate's template does not render.
#[allow(clippy::too_many_arguments)]
pub fn crate_entry_runs(
    ctx: &Context,
    log: &crate::log::StageLogger,
    stage: &str,
    label: &str,
    crate_name: &str,
    skip: Option<&StringOrBool>,
    if_condition: Option<&str>,
    render: impl Fn(&str) -> Result<String>,
) -> Result<bool> {
    let verdict = if let Some(s) = skip
        && s.try_evaluates_to_true(&render).with_context(|| {
            format!("{stage}: render the skip template of {label} for crate '{crate_name}'")
        })? {
        GateVerdict::Skip
    } else if !crate::config::evaluate_if_condition(
        if_condition,
        &format!("{label} for crate '{crate_name}'"),
        &render,
    )? {
        GateVerdict::IfFalsy
    } else {
        return Ok(true);
    };
    report_crate_gate(ctx, log, stage, label, crate_name, verdict);
    Ok(false)
}

/// Whether `template` reads a variable a crate's own release sets: one of
/// [`CRATE_TAG_VARS`](crate::release_tag::CRATE_TAG_VARS) (`Version`, `Tag`,
/// `Major`, `PreviousTag`, …) or its
/// [`RELEASE_URL_VAR`](crate::crate_scope::RELEASE_URL_VAR), the variables a
/// crate with no release tag cannot give. Only a name the template reads at
/// the root of its context counts ([`crate::template::root_variables`]):
/// `{{ eq .Env.Version "1" }}`, `{{ eq .Var.Tag "x" }}` and
/// `{{ contains .ProjectName "Major" }}` read none.
pub fn template_reads_version(template: &str) -> bool {
    crate::template::root_variables(template)
        .iter()
        .any(|name| {
            crate::release_tag::CRATE_TAG_VARS.contains(&name.as_str())
                || name == crate::crate_scope::RELEASE_URL_VAR
        })
}

/// [`template_reads_version`] of a `skip` / `skip_upload` / flag value; a
/// boolean reads nothing.
pub fn gate_reads_version(gate: &StringOrBool) -> bool {
    match gate {
        StringOrBool::Bool(_) => false,
        StringOrBool::String(t) => template_reads_version(t),
    }
}

/// The warning for a gated entry of a crate with no release tag
/// ([`entry_gate`]): a gate template that reads a tag variable
/// ([`template_reads_version`]) is read as active; any other template is
/// evaluated.
pub fn untagged_gate_warning(crate_name: &str) -> String {
    format!(
        "crate '{crate_name}' has no release tag, so a skip or if template on its entries that reads the version or tag is read as active rather than under another crate's version; a template reading anything else is evaluated"
    )
}

/// Read an entry's `skip:`, `skip_upload:` and `if:` gates, in that order,
/// and return the first one that turns it off, or [`GateVerdict::Active`].
///
/// `crate_name` is the crate whose scope the gates render in: the crate
/// that declares the entry, or the crate a top-level entry is read for. The
/// gates render in that crate's own scope
/// ([`crate_scoped_vars_if_tagged`](crate::crate_scope::crate_scoped_vars_if_tagged)),
/// so a separately tagged crate's `if: '{{ eq .Version "2.0.0" }}'` reads its
/// own version. `None` renders in the scope of the crate the publish pass in
/// progress publishes, else in the scope `ctx` holds now (a crate scope a
/// stage entered, or the run's own).
///
/// `skip_upload: auto` turns the entry off when the scope's `Prerelease` is
/// set. A value that is neither a boolean spelling nor `auto` is read as
/// `false`; `warn` is the logger that says so, `None` on the plan readers,
/// which ask the same entry many times.
///
/// A separately tagged crate with no release tag
/// ([`crate_tag_unresolved`](crate::crate_scope::crate_tag_unresolved)) has
/// no version to read, and the run's scope holds a sibling's. Its literal
/// gates (`skip: true`, `skip_upload: false`, `if: "false"`) read no version
/// and are evaluated first, so `skip: true` still turns the entry off, and so
/// is a template that names no version variable ([`template_reads_version`]),
/// such as `{{ eq .CrateName "app" }}`. A template that names one (and
/// `skip_upload: auto`, which reads the prerelease) lets the entry through,
/// and when no other gate turned it off the entry counts as active with one
/// warning per crate naming the crate.
///
/// # Errors
///
/// A gate's template does not render, or the crate's tag is not a version.
pub fn entry_gate(
    ctx: &Context,
    crate_name: Option<&str>,
    skip: Option<&StringOrBool>,
    skip_upload: Option<&StringOrBool>,
    if_condition: Option<&str>,
    warn: Option<&crate::log::StageLogger>,
) -> Result<GateVerdict> {
    let owner = crate_name
        .map(str::to_string)
        .or_else(|| crate::crate_scope::publish_pass_crate(ctx));
    let skip_upload_reads_version = |s: &StringOrBool| match s {
        StringOrBool::Bool(_) => false,
        StringOrBool::String(t) => gate_reads_version(s) || t.trim().eq_ignore_ascii_case("auto"),
    };
    let if_templated =
        crate::config::active_if_gate(if_condition).is_some_and(template_reads_version);
    let templated = skip.is_some_and(gate_reads_version)
        || skip_upload.is_some_and(skip_upload_reads_version)
        || if_templated;
    let untagged = owner
        .as_deref()
        .filter(|name| templated && crate::crate_scope::crate_tag_unresolved(ctx, name));
    let vars = match owner.as_deref() {
        Some(name) => {
            std::borrow::Cow::Owned(crate::crate_scope::crate_scoped_vars_if_tagged(ctx, name)?)
        }
        None => std::borrow::Cow::Borrowed(ctx.template_vars()),
    };
    let render = |t: &str| crate::template::render(t, &vars);
    // On an untagged crate a gate that reads the version would read a
    // sibling's; every other gate (a literal, a `CrateName` test) is read.
    let skip = skip.filter(|s| untagged.is_none() || !gate_reads_version(s));
    let skip_upload = skip_upload.filter(|s| untagged.is_none() || !skip_upload_reads_version(s));
    let if_condition = if_condition.filter(|_| untagged.is_none() || !if_templated);
    if let Some(s) = skip
        && s.try_evaluates_to_true(render)
            .context("render skip template")?
    {
        return Ok(GateVerdict::Skip);
    }
    if let Some(s) = skip_upload {
        let value = match s {
            StringOrBool::Bool(b) => b.to_string(),
            StringOrBool::String(t) => render(t).context("render skip_upload template")?,
        };
        let value = value.trim();
        let off = if value.eq_ignore_ascii_case("auto") {
            vars.get("Prerelease").is_some_and(|p| !p.is_empty())
        } else if crate::config::is_true_spelling(value) {
            true
        } else {
            if let Some(log) = warn
                && !value.is_empty()
                && !crate::config::is_false_spelling(value)
            {
                log.warn(&format!(
                    "unrecognized skip_upload value {value:?} (expected \"true\", \"false\", \"1\", \"0\" or \"auto\"); treating as false"
                ));
            }
            false
        };
        if off {
            return Ok(GateVerdict::SkipUpload);
        }
    }
    if !crate::config::evaluate_if_condition(if_condition, "entry", render)? {
        return Ok(GateVerdict::IfFalsy);
    }
    if let Some(name) = untagged {
        warn_untagged_once(ctx, name);
    }
    Ok(GateVerdict::Active)
}

/// Print [`untagged_gate_warning`] for `crate_name` once per run.
pub fn warn_untagged_once(ctx: &Context, crate_name: &str) {
    if ctx.claim_once(&untagged_claim_key(crate_name)) {
        ctx.logger("publish")
            .warn(&untagged_gate_warning(crate_name));
    }
}

fn untagged_claim_key(crate_name: &str) -> String {
    format!("untagged-gate:{crate_name}")
}

/// Whether [`warn_untagged_once`] has given `crate_name`'s warning on `ctx`.
/// Asking claims the warning, so it is asked once, after every gate is read.
pub fn untagged_warning_given(ctx: &Context, crate_name: &str) -> bool {
    !ctx.claim_once(&untagged_claim_key(crate_name))
}

/// True when a config entry is inactive for this run ([`entry_gate`] turns
/// it off), for requirement derivation: a `skip: true` entry must not demand
/// tools or credentials from preflight. A gate that does not render counts
/// as ACTIVE, so preflight over-collects and never silently drops a
/// requirement.
pub fn entry_inactive(
    ctx: &Context,
    crate_name: Option<&str>,
    skip: Option<&StringOrBool>,
    skip_upload: Option<&StringOrBool>,
    if_condition: Option<&str>,
) -> bool {
    entry_gate(ctx, crate_name, skip, skip_upload, if_condition, None).is_ok_and(|v| !v.is_active())
}

/// The gates of a top-level entry, as [`top_level_entry_gate`] reads them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryGate {
    /// One verdict in the scope the run holds: the crates share one version,
    /// or the run has no separately tagged crate to read.
    Run(GateVerdict),
    /// One verdict per crate the entry selects, in the crate's own scope.
    /// Empty inside a publish pass whose crate the entry's `ids:` do not
    /// select.
    Crates(Vec<(String, GateVerdict)>),
}

impl EntryGate {
    /// Whether the entry runs for any crate.
    pub fn is_active(&self) -> bool {
        match self {
            EntryGate::Run(v) => v.is_active(),
            EntryGate::Crates(crates) => crates.iter().any(|(_, v)| v.is_active()),
        }
    }

    /// The crates the entry selects whose gate turns it off, with the gate.
    pub fn gated_off(&self) -> Vec<(&str, GateVerdict)> {
        match self {
            EntryGate::Run(_) => Vec::new(),
            EntryGate::Crates(crates) => crates
                .iter()
                .filter(|(_, v)| !v.is_active())
                .map(|(c, v)| (c.as_str(), *v))
                .collect(),
        }
    }

    /// The crates the entry runs for, `None` when it reads the run's scope.
    pub fn runs_for(&self) -> Option<Vec<&str>> {
        match self {
            EntryGate::Run(_) => None,
            EntryGate::Crates(crates) => Some(
                crates
                    .iter()
                    .filter(|(_, v)| v.is_active())
                    .map(|(c, _)| c.as_str())
                    .collect(),
            ),
        }
    }

    /// The skip line of every crate this gate turns the entry off for, or
    /// the one line of a run-scope gate that turns it off; empty when the
    /// entry runs everywhere it was read. `ids` names the entry's `ids:` in
    /// the line of a publish pass whose crate they do not select.
    pub fn skip_lines(&self, ctx: &Context, label: &str, ids: Option<&[String]>) -> Vec<String> {
        match self {
            EntryGate::Run(v) if !v.is_active() => vec![v.skip_line(label, None)],
            EntryGate::Run(_) => Vec::new(),
            EntryGate::Crates(crates) if crates.is_empty() => {
                let crates: Vec<String> = match crate::crate_scope::publish_pass_crate(ctx) {
                    Some(pass) => vec![pass],
                    None => ctx
                        .config
                        .selected_crates(crate::crate_scope::run_selection(ctx))
                        .into_iter()
                        .map(|c| c.name.clone())
                        .collect(),
                };
                let (noun, whose) = if crates.len() == 1 {
                    ("crate", "the crate's")
                } else {
                    ("crates", "their")
                };
                vec![format!(
                    "skipped {label} for {noun} '{}' — its ids [{}] select none of {whose} artifacts",
                    crates.join("', '"),
                    ids.unwrap_or_default().join(", ")
                )]
            }
            EntryGate::Crates(_) => self
                .gated_off()
                .into_iter()
                .map(|(c, v)| v.skip_line(label, Some(c)))
                .collect(),
        }
    }

    /// Whether the entry runs for the artifacts of `crate_name`: its gate is
    /// on for that crate, or the crate is none the entry was read under and
    /// the run releases it (an artifact no configured crate owns, or one of
    /// a selected crate the entry was not read under, goes where the entry
    /// goes). An artifact of a configured crate outside the run's selection
    /// (`--crate app` beside a merged dist holding `core`'s) is not this
    /// run's to publish.
    pub fn admits(&self, ctx: &Context, crate_name: &str) -> bool {
        match self {
            EntryGate::Run(v) => v.is_active(),
            EntryGate::Crates(crates) => {
                self.is_active()
                    && match crates.iter().find(|(c, _)| c == crate_name) {
                        Some((_, v)) => v.is_active(),
                        None => {
                            ctx.config.find_crate(crate_name).is_none()
                                || ctx
                                    .config
                                    .selected_crates(crate::crate_scope::run_selection(ctx))
                                    .iter()
                                    .any(|c| c.name == crate_name)
                        }
                    }
            }
        }
    }
}

/// Read a top-level entry's gates (`artifactories:`, `uploads:`,
/// `cloudsmiths:`, `gemfury:`, `iru:`, a top-level `homebrew_casks:` entry,
/// the `announce:` block) under each crate whose artifacts it can handle.
///
/// - When the crates share one version: once, in the run's scope.
/// - Inside a publish pass: under the pass's crate, when the entry's `ids:`
///   select it ([`entry_selects_crates`](crate::crate_scope::entry_selects_crates));
///   else no crate at all, so the entry is inactive for the pass.
/// - Outside a pass: under each selected crate the entry selects
///   ([`top_level_entry_crates`](crate::crate_scope::top_level_entry_crates)),
///   none when its `ids:` select no crate of the run. This is also the
///   scope of a run that releases one separately tagged crate, whose
///   publishing stages run in that crate's scope.
///
/// Plan time (preflight, requirements), the dispatcher's inactive check and
/// the publish-time decision all call this, so they agree on every crate.
///
/// # Errors
///
/// A gate's template does not render under a crate.
pub fn top_level_entry_gate(
    ctx: &Context,
    ids: Option<&[String]>,
    skip: Option<&StringOrBool>,
    skip_upload: Option<&StringOrBool>,
    if_condition: Option<&str>,
    warn: Option<&crate::log::StageLogger>,
) -> Result<EntryGate> {
    let read = |c: &str| -> Result<(String, GateVerdict)> {
        let verdict = entry_gate(ctx, Some(c), skip, skip_upload, if_condition, warn)
            .with_context(|| format!("crate '{c}'"))?;
        Ok((c.to_string(), verdict))
    };
    if !crate::crate_scope::crates_tagged_separately(ctx) {
        return Ok(EntryGate::Run(entry_gate(
            ctx,
            None,
            skip,
            skip_upload,
            if_condition,
            warn,
        )?));
    }
    let crates = match crate::crate_scope::publish_pass_crate(ctx) {
        Some(pass) => {
            let selects = ids.filter(|ids| !ids.is_empty()).is_none_or(|ids| {
                crate::crate_scope::entry_selects_crates(ctx, ids).contains(&pass)
            });
            if selects { vec![pass] } else { Vec::new() }
        }
        None => crate::crate_scope::top_level_entry_crates(ctx, ids),
    };
    crates
        .iter()
        .map(|c| read(c))
        .collect::<Result<Vec<_>>>()
        .map(EntryGate::Crates)
}

/// True when a top-level entry runs for no crate ([`top_level_entry_gate`]),
/// for requirement derivation; a gate that does not render counts as
/// active.
pub fn top_level_entry_inactive(
    ctx: &Context,
    ids: Option<&[String]>,
    skip: Option<&StringOrBool>,
    skip_upload: Option<&StringOrBool>,
    if_condition: Option<&str>,
) -> bool {
    top_level_entry_gate(ctx, ids, skip, skip_upload, if_condition, None)
        .is_ok_and(|g| !g.is_active())
}

/// [`entry_inactive`] for a repository-level entry published once, under
/// one crate (`npms:`, `pypis:`, `homebrew_cores:`, `mcp:`, `schemastore:`,
/// `dockerhub:`, a top-level `aur_sources:` entry): the gates read the scope
/// of the crate that owns it
/// ([`owned_entry_crate`](crate::crate_scope::owned_entry_crate) of
/// `owner`), the scope it publishes under.
pub fn owned_entry_inactive(
    ctx: &Context,
    owner: &str,
    skip: Option<&StringOrBool>,
    skip_upload: Option<&StringOrBool>,
    if_condition: Option<&str>,
) -> bool {
    let crate_name = crate::crate_scope::owned_entry_crate(ctx, owner);
    entry_inactive(ctx, Some(crate_name), skip, skip_upload, if_condition)
}

/// Read a build-stage entry's gates (a `signs:` entry's `if`, an `sboms:`
/// entry's `skip`, …) under the crate of one artifact it handles, so a
/// per-crate workspace decides `app`'s archive by `app`'s version and
/// `core`'s by `core`'s. In single-crate and lockstep modes the crate's
/// scope is the run's with the crate's `CrateName`, so a gate
/// `{{ eq .CrateName "app" }}` reads the artifact's crate in every mode. An
/// artifact no configured crate owns reads the run's scope.
///
/// # Errors
///
/// A gate's template does not render, or the crate's tag is not a version.
pub fn artifact_gate(
    ctx: &Context,
    crate_name: &str,
    skip: Option<&StringOrBool>,
    if_condition: Option<&str>,
) -> Result<GateVerdict> {
    let owner = ctx
        .config
        .find_crate(crate_name)
        .is_some()
        .then_some(crate_name);
    entry_gate(ctx, owner, skip, None, if_condition, None)
}

/// Whether a build-stage flag (`upx.enabled`, a positive gate) is on for an
/// artifact of `crate_name`, read in that crate's scope
/// ([`artifact_gate_with`]). A crate with no release tag reads a templated
/// flag as on.
///
/// # Errors
///
/// The flag's template does not render, or the crate's tag is not a version.
pub fn artifact_flag(ctx: &Context, crate_name: &str, flag: &StringOrBool) -> Result<bool> {
    artifact_gate_with(ctx, crate_name, gate_reads_version(flag), true, |render| {
        flag.try_evaluates_to_true(render)
    })
}

/// Evaluate a build-stage gate of its own shape (notarize's `skip` with its
/// `enabled:` alias) for an artifact of `crate_name`. `evaluate` is handed
/// the renderer of that crate's scope when the crate is configured
/// ([`crate_scoped_vars_if_tagged`](crate::crate_scope::crate_scoped_vars_if_tagged):
/// its own tag's variables when the crates tag separately, the run's with its
/// `CrateName` otherwise), else of the scope in effect.
///
/// A separately tagged crate with no release tag has no version to read, so
/// a gate that reads one (`reads_version`, [`gate_reads_version`] of the
/// gate) returns `untagged` (the answer that leaves the entry on) with the
/// one warning [`entry_gate`] gives, never a read under a sibling's version.
/// `reads_version` describes the one gate `evaluate` reads: a caller with a
/// literal gate beside a templated one reads the literal one first, in its
/// own call, as [`entry_gate`] does.
///
/// # Errors
///
/// `evaluate` fails, or the crate's tag is not a version.
pub fn artifact_gate_with<T>(
    ctx: &Context,
    crate_name: &str,
    reads_version: bool,
    untagged: T,
    evaluate: impl FnOnce(&dyn Fn(&str) -> Result<String>) -> Result<T>,
) -> Result<T> {
    let owner = ctx
        .config
        .find_crate(crate_name)
        .is_some()
        .then_some(crate_name);
    if let Some(name) = owner
        && reads_version
        && crate::crate_scope::crate_tag_unresolved(ctx, name)
    {
        warn_untagged_once(ctx, name);
        return Ok(untagged);
    }
    let vars = match owner {
        Some(name) => {
            std::borrow::Cow::Owned(crate::crate_scope::crate_scoped_vars_if_tagged(ctx, name)?)
        }
        None => std::borrow::Cow::Borrowed(ctx.template_vars()),
    };
    evaluate(&|t: &str| crate::template::render(t, &vars))
}

/// Split `items` by whether `keep` admits the crate each belongs to, asking
/// `keep` once per crate. Returns the kept items in their order and the
/// crates left out, each named once in the order first met, so a build
/// stage gating its artifacts per crate prints one line per crate.
///
/// # Errors
///
/// `keep` fails for a crate.
pub fn partition_by_crate<T>(
    items: Vec<T>,
    crate_of: impl Fn(&T) -> &str,
    mut keep: impl FnMut(&str) -> Result<bool>,
) -> Result<(Vec<T>, Vec<String>)> {
    let mut verdicts: Vec<(String, bool)> = Vec::new();
    let mut kept = Vec::with_capacity(items.len());
    let mut left_out: Vec<String> = Vec::new();
    for item in items {
        let crate_name = crate_of(&item);
        let admitted = match verdicts.iter().find(|(c, _)| c == crate_name) {
            Some((_, v)) => *v,
            None => {
                let v = keep(crate_name)?;
                verdicts.push((crate_name.to_string(), v));
                if !v {
                    left_out.push(crate_name.to_string());
                }
                v
            }
        };
        if admitted {
            kept.push(item);
        }
    }
    Ok((kept, left_out))
}

#[cfg(test)]
mod tests;
