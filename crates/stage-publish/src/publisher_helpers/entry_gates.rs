//! The gates of a publisher entry, read through the one reader in
//! [`anodizer_core::entry_gate`]: whether an entry is inactive for the
//! plan, and, at publish time, which crates a top-level entry runs for.

/// True when a publisher entry is statically inactive for this run: its
/// `skip:` / `skip_upload:` evaluates truthy, or its `if:` condition
/// renders falsy. Mirrors the run-path gating for requirement derivation —
/// a `skip: true` entry must not demand credentials from preflight.
/// Anything unrenderable is treated as ACTIVE so preflight over-collects;
/// under-collecting would be silent. `crate_name` is the crate declaring
/// the entry, whose own scope the gates render in
/// ([`anodizer_core::env_preflight::entry_inactive`]).
pub(crate) fn entry_inactive(
    ctx: &anodizer_core::context::Context,
    crate_name: Option<&str>,
    skip: Option<&anodizer_core::config::StringOrBool>,
    skip_upload: Option<&anodizer_core::config::StringOrBool>,
    if_condition: Option<&str>,
) -> bool {
    anodizer_core::env_preflight::entry_inactive(ctx, crate_name, skip, skip_upload, if_condition)
}

/// [`entry_inactive`] for a top-level entry whose `ids:` can select several
/// crates: inactive only when its gates are off under every crate it
/// selects ([`anodizer_core::env_preflight::top_level_entry_inactive`]).
pub(crate) fn top_level_entry_inactive(
    ctx: &anodizer_core::context::Context,
    ids: Option<&[String]>,
    skip: Option<&anodizer_core::config::StringOrBool>,
    skip_upload: Option<&anodizer_core::config::StringOrBool>,
    if_condition: Option<&str>,
) -> bool {
    anodizer_core::env_preflight::top_level_entry_inactive(
        ctx,
        ids,
        skip,
        skip_upload,
        if_condition,
    )
}

/// Read a top-level entry's gates at publish time through the same reader
/// the plan uses ([`anodizer_core::entry_gate::top_level_entry_gate`]) and
/// print what they decide.
///
/// `None` when the entry runs for no crate: each skip line is printed (the
/// gate that turned it off, under each crate it was read for, or the
/// `ids:` a publish pass's crate is not selected by). Otherwise the gate,
/// whose [`EntryGate::admits`](anodizer_core::entry_gate::EntryGate::admits)
/// keeps a gated-off crate's artifacts out of the upload. A crate gated off
/// beside one that runs is printed and recorded as an entry skip, so the
/// summary row names it, and one line names the crates the entry runs for.
///
/// # Errors
///
/// A gate's template does not render.
pub(crate) fn top_level_entry_run(
    ctx: &anodizer_core::context::Context,
    log: &anodizer_core::log::StageLogger,
    publisher: &str,
    label: &str,
    gates: TopLevelGates<'_>,
) -> anyhow::Result<Option<anodizer_core::entry_gate::EntryGate>> {
    let gate = anodizer_core::entry_gate::top_level_entry_gate(
        ctx,
        gates.ids,
        gates.skip,
        gates.skip_upload,
        gates.if_condition,
        Some(log),
    )
    .map_err(|e| e.context(format!("{label}: read the skip and if gates")))?;
    let lines = gate.skip_lines(ctx, label, gates.ids);
    for line in &lines {
        log.status(line);
    }
    if !gate.is_active() {
        return Ok(None);
    }
    let off = gate.gated_off();
    if !off.is_empty() {
        for (crate_name, verdict) in &off {
            ctx.remember_skip(
                publisher,
                &format!("{label} for crate '{crate_name}'"),
                &gated_off_reason(crate_name, *verdict),
            );
        }
        let runs = gate.runs_for().unwrap_or_default();
        log.status(&format!(
            "{label} runs for {}; gated off for {}",
            crate_list(&runs),
            crate_list(&off.iter().map(|(c, _)| *c).collect::<Vec<_>>())
        ));
    }
    Ok(Some(gate))
}

/// [`top_level_entry_run`] for a publisher that runs once per artifact
/// crate ([`anodizer_core::crate_scope::for_each_artifact_crate`]): the
/// entry's gates read under `only_crate` (the run's scope when `None`) by
/// the one reader, its skip line printed, and a crate it turns off recorded
/// as an entry skip so the row names it. `true` when the entry runs.
///
/// # Errors
///
/// A gate's template does not render.
pub(crate) fn artifact_crate_entry_runs(
    ctx: &anodizer_core::context::Context,
    log: &anodizer_core::log::StageLogger,
    publisher: &str,
    label: &str,
    only_crate: Option<&str>,
    gates: TopLevelGates<'_>,
) -> anyhow::Result<bool> {
    let verdict = anodizer_core::entry_gate::entry_gate(
        ctx,
        only_crate,
        gates.skip,
        gates.skip_upload,
        gates.if_condition,
        Some(log),
    )
    .map_err(|e| e.context(format!("{label}: read the skip and if gates")))?;
    if verdict.is_active() {
        return Ok(true);
    }
    log.status(&verdict.skip_line(label, only_crate));
    if let Some(crate_name) = only_crate {
        ctx.remember_skip(
            publisher,
            &format!("{label} for crate '{crate_name}'"),
            &gated_off_reason(crate_name, verdict),
        );
    }
    Ok(false)
}

/// The reason a row records for a crate an entry's gate turned off, naming
/// the crate, since the entry may still run for another.
fn gated_off_reason(crate_name: &str, verdict: anodizer_core::entry_gate::GateVerdict) -> String {
    format!("gated off for crate '{crate_name}' ({})", verdict.reason())
}

/// `crate 'a'` or `crates 'a', 'b'`.
fn crate_list(crates: &[&str]) -> String {
    let names = crates
        .iter()
        .map(|c| format!("'{c}'"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{} {names}",
        if crates.len() == 1 { "crate" } else { "crates" }
    )
}

/// The gates of a top-level entry, as [`top_level_entry_run`] and
/// [`top_level_inactive_lines`] read them.
#[derive(Clone, Copy, Default)]
pub(crate) struct TopLevelGates<'a> {
    pub ids: Option<&'a [String]>,
    pub skip: Option<&'a anodizer_core::config::StringOrBool>,
    pub skip_upload: Option<&'a anodizer_core::config::StringOrBool>,
    pub if_condition: Option<&'a str>,
}

/// The skip lines of a top-level entry the dispatcher found inactive
/// ([`anodizer_core::Publisher::inactive_entry_lines`]): the same lines
/// [`top_level_entry_run`] prints, from the same reader. A gate that does
/// not render yields nothing here; the run reports it.
pub(crate) fn top_level_inactive_lines(
    ctx: &anodizer_core::context::Context,
    label: &str,
    gates: TopLevelGates<'_>,
) -> Vec<String> {
    anodizer_core::entry_gate::top_level_entry_gate(
        ctx,
        gates.ids,
        gates.skip,
        gates.skip_upload,
        gates.if_condition,
        None,
    )
    .map(|g| g.skip_lines(ctx, label, gates.ids))
    .unwrap_or_default()
}

/// [`entry_inactive`] for a repository-level entry published once, under
/// the crate that owns it
/// ([`anodizer_core::env_preflight::owned_entry_inactive`]).
pub(crate) fn owned_entry_inactive(
    ctx: &anodizer_core::context::Context,
    owner: &str,
    skip: Option<&anodizer_core::config::StringOrBool>,
    skip_upload: Option<&anodizer_core::config::StringOrBool>,
    if_condition: Option<&str>,
) -> bool {
    anodizer_core::env_preflight::owned_entry_inactive(ctx, owner, skip, skip_upload, if_condition)
}
