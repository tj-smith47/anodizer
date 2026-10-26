//! Shared boilerplate for `Publisher` trait wrappers.
//!
//! Each top-level publisher in this crate has the same shape: a unit struct,
//! `new()` / `Default`, and a `Publisher` impl whose `name`, `group`,
//! `required`, and `rollback_scope_needed` methods are all constant returns.
//! The only per-publisher bodies are `run`, `rollback`, and `preflight`.
//!
//! The `simple_publisher!` macro emits the boilerplate so each publisher
//! file carries only the methods that vary. Per-publisher impls add `run`,
//! `rollback`, and `preflight` in their own `impl Publisher for X { ... }`
//! block. Rust permits the constant-returning methods to live in a separate
//! `impl Publisher` block from the per-publisher bodies — the trait is
//! satisfied across the union of all `impl Publisher for X` blocks for `X`.
//!
//! [`rollback_empty_warning_msg`] returns the exact message a publisher
//! emits when `rollback()` is invoked with no evidence to act on. Exposed
//! as a free function so unit tests can check the wording without needing to
//! capture stderr (`eprintln!` cannot be intercepted from the same process
//! portably). Publishers whose `rollback()` is a no-op when evidence is
//! empty call this helper for the user-facing warn line.
//!
//! [`is_top_level_block_configured`] is the canonical shape for the
//! `is_X_configured` predicates that read a `Option<Vec<_>>` field on
//! [`anodizer_core::config::Config`]: a publisher counts as configured iff
//! the field is `Some` and the inner vec is non-empty. Empty-vec keeps the
//! field present in serialized config but disables the publisher, matching
//! the behavior of every `publish_to_*` body that early-returns on the
//! same condition.

/// Re-export of [`anodizer_core::rollback_empty_warning_msg`] under the
/// crate-local path. The canonical implementation lives in
/// `anodizer_core` so `stage-blob`'s `BlobPublisher` can share the exact
/// same wording — every publisher that needs an empty-evidence warn goes
/// through this single helper.
pub(crate) use anodizer_core::rollback_empty_warning_msg;

/// Why an entry is disqualified when its `repository:` names no `owner`/`name`
/// pair: the index it pushes to (tap, bucket, overlay, plugin index, winget
/// fork) has nowhere to go, but every sibling entry can still publish, so
/// the entry is skipped and the publisher continues.
///
/// One spelling for every publisher, so the same defect reads the same way in
/// the run summary whichever publisher hit it.
pub(crate) const MISSING_REPOSITORY_REASON: &str = "repository.name is not set";

/// Canonical `is_X_configured` shape for a top-level publisher block whose
/// presence on [`anodizer_core::config::Config`] is `Option<Vec<T>>`.
///
/// True iff the field is `Some` and the inner vec is non-empty. Empty-vec
/// is treated as not-configured because every `publish_to_*` function with
/// this config shape early-returns on the same condition.
pub(crate) fn is_top_level_block_configured<T>(field: Option<&Vec<T>>) -> bool {
    field.is_some_and(|v| !v.is_empty())
}

/// Canonical per-crate dispatch predicate: true when the named crate (in
/// the FULL crate universe — top-level plus workspace crates) carries the
/// publisher's `publish.<X>` block.
///
/// `block` is the publisher's single config accessor (e.g.
/// `crate::scoop::block`), shared with the registry's any-crate gate
/// ([`is_any_crate_block_configured`]) so a publisher's dispatch universe
/// and its registration gate key on the same field by construction.
pub(crate) fn is_per_crate_block_configured<T>(
    ctx: &anodizer_core::context::Context,
    crate_name: &str,
    block: impl Fn(&anodizer_core::config::PublishConfig) -> Option<&T>,
) -> bool {
    ctx.config
        .crate_universe()
        .into_iter()
        .any(|c| c.name == crate_name && c.publish.as_ref().and_then(&block).is_some())
}

/// Canonical any-crate registration gate: true when ANY crate in the full
/// crate universe carries the publisher's `publish.<X>` block. Shares the
/// same per-publisher `block` accessor as
/// [`is_per_crate_block_configured`], so a publisher's registration gate
/// cannot exclude a crate its per-crate dispatch would include.
pub(crate) fn is_any_crate_block_configured<T>(
    ctx: &anodizer_core::context::Context,
    block: impl Fn(&anodizer_core::config::PublishConfig) -> Option<&T>,
) -> bool {
    ctx.config
        .crate_universe()
        .into_iter()
        .any(|c| c.publish.as_ref().and_then(&block).is_some())
}

/// Operator-facing publisher-entry line for a per-crate publisher: names
/// the publisher and how many selected crates it is scanning. One format
/// string for every per-crate publisher, so the `starting … publish —
/// scanning` family stays a single grep target (per-file copies kept the
/// wording aligned only by copy discipline, and upstream-AUR shipped with
/// no entry line at all).
pub(crate) fn run_start_message(publisher: &str, selected_total: usize) -> String {
    let article = if publisher.starts_with(['a', 'e', 'i', 'o', 'u']) {
        "an"
    } else {
        "a"
    };
    format!(
        "starting {publisher} publish — scanning {} for {article} {publisher} config block",
        count_noun(selected_total, "selected crate", "selected crates")
    )
}

pub(crate) use anodizer_core::text::count_noun;

mod entry_gates;
pub(crate) use entry_gates::*;

/// Final summary a per-crate publisher emits at exit. `considered` counts the
/// crates whose configured predicate passed and whose publish call was
/// reached — NOT the crates that pushed, since the dry-run and skip paths
/// inside that call are still a successful run of the right code path.
///
/// One format string for every publisher, for the same reason as
/// [`run_start_message`]: per-file copies drifted (`selected` in one,
/// `configured` in the other seven) while naming the same event.
pub(crate) fn run_done_message(publisher: &str, considered: usize) -> String {
    run_done_message_detailed(publisher, considered, "crate", None)
}

/// As [`run_done_message`], for a publisher that counts something other than
/// crates (`unit_noun`, a singular noun that takes an `s` plural) or breaks
/// its count down (`detail`, rendered in parentheses) — homebrew counts
/// formula crates and casks together.
pub(crate) fn run_done_message_detailed(
    publisher: &str,
    considered: usize,
    unit_noun: &str,
    detail: Option<&str>,
) -> String {
    let breakdown = detail.map(|d| format!(" ({d})")).unwrap_or_default();
    let count = count_noun(
        considered,
        &format!("configured {unit_noun}"),
        &format!("configured {unit_noun}s"),
    );
    format!("finished {publisher} publish — {count} considered{breakdown}")
}

/// Warning a per-crate publisher emits when it was registered (some crate
/// carries its config block) but the run path reached zero crates: the
/// `--crate` / `--all` selection filtered every configured crate out, and
/// without this line the publisher's `succeeded` status hides that nothing was
/// pushed.
pub(crate) fn run_no_eligible_crates_warning(publisher: &str, selected_total: usize) -> String {
    run_no_eligible_crates_warning_with(publisher, selected_total, None, None)
}

/// As [`run_no_eligible_crates_warning`], for a publisher with a second
/// configuration block: `also_missing` extends the diagnosis clause and
/// `also_fix` the remediation clause, so an operator using that block learns it
/// satisfies the publisher too.
pub(crate) fn run_no_eligible_crates_warning_with(
    publisher: &str,
    selected_total: usize,
    also_missing: Option<&str>,
    also_fix: Option<&str>,
) -> String {
    let article = if publisher.starts_with(['a', 'e', 'i', 'o', 'u']) {
        "an"
    } else {
        "a"
    };
    let missing = also_missing.map(|m| format!(" {m}")).unwrap_or_default();
    let fix = also_fix.map(|f| format!(", {f}")).unwrap_or_default();
    let total = count_noun(selected_total, "effective crate", "effective crates");
    format!(
        "{publisher} publisher registered but 0 of {total} had {article} {publisher} \
         config block{missing} — nothing pushed. Check that --crate / --all selects a \
         crate whose publish.{publisher} block is set{fix}."
    )
}

/// Operator-facing line for a selected crate that carries no
/// `publish.<X>` block. Replaces what used to be a silent `continue` —
/// operators need to see why a per-crate publish was a no-op; a blank log
/// leaves them guessing. Shared wording for the same reason as
/// [`run_start_message`].
pub(crate) fn no_config_block_message(publisher: &str, crate_name: &str) -> String {
    format!("skipped {publisher} for crate '{crate_name}' — no {publisher} config block")
}

/// Turn a per-entry skip into a recorded skip, leaving every other error
/// alone.
///
/// `Err` carrying an [`anodizer_core::pipe_skip::EntrySkip`] means the entry
/// is disqualified but its siblings are not: the reason ends up in the run's
/// intentional-skip summary and the caller receives `Ok(None)` so it can move
/// to the next entry. Any other error is returned unchanged.
pub(crate) fn absorb_entry_skip<T>(
    ctx: &anodizer_core::context::Context,
    log: &anodizer_core::log::StageLogger,
    publisher: &str,
    label: &str,
    result: anyhow::Result<T>,
) -> anyhow::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(err) => match anodizer_core::pipe_skip::entry_skip_reason(&err) {
            Some(reason) => {
                record_entry_skip(ctx, log, publisher, label, reason);
                Ok(None)
            }
            None => Err(err),
        },
    }
}

/// The pull-request token for `repo`, resolved before the entry's clone and
/// push through the shared chain ([`crate::util::resolve_pr_token`]):
/// `pull_request.token`, `repository.token`, the publisher's own variable
/// `env_var`, the run token on a GitHub run, then `ANODIZER_GITHUB_TOKEN` /
/// `GITHUB_TOKEN` / `GH_TOKEN`.
///
/// A link that does not render is an entry skip: the failure is this entry's
/// alone, and resolving it here is what keeps a misconfigured template from
/// leaving a pushed branch with no pull request behind it on every run. The
/// result goes through [`absorb_entry_skip`] like every other entry
/// disqualification.
pub(crate) fn pr_token_before_push(
    ctx: &anodizer_core::context::Context,
    repo: Option<&anodizer_core::config::RepositoryConfig>,
    env_var: &str,
) -> anyhow::Result<Option<String>> {
    crate::util::resolve_pr_token(ctx, repo, Some(env_var))
        .map_err(|e| anodizer_core::pipe_skip::entry_skip(format!("{e:#}")))
}

/// Record one disqualified entry in the run's intentional-skip summary and
/// log the operator-facing line for it.
pub(crate) fn record_entry_skip(
    ctx: &anodizer_core::context::Context,
    log: &anodizer_core::log::StageLogger,
    publisher: &str,
    label: &str,
    reason: &str,
) {
    log.skip_line(
        ctx.options.show_skipped,
        &format!("skipped {publisher} for '{label}' — {reason}"),
    );
    ctx.remember_skip(publisher, label, reason);
}

/// Whether an entry skip recorded under the stage label `stage` belongs to
/// `publisher`.
///
/// A skip ends up under the publisher's own name or under a `<publisher>-<sub>`
/// sub-label (`homebrew-cask` belongs to the `homebrew` publisher), so both
/// spellings count. A stage that is itself a publisher token is never another
/// publisher's sub-label: `homebrew-core` is its own publisher, and its skips
/// belong to its own outcome and skip line.
///
/// One rule for both directions — which publisher COLLECTS a label in
/// [`entry_skip_reasons`], and which publisher's `evaluate_entry_skips` call
/// COVERS it. A label the two answered differently would be collected by
/// nobody while looking covered.
pub(crate) fn skip_label_belongs_to(stage: &str, publisher: &str) -> bool {
    stage == publisher
        || (stage.starts_with(&format!("{publisher}-"))
            && !anodizer_core::PublisherKind::all().any(|k| k.token() == stage))
}

/// Every reason an entry of `publisher` recorded when it disqualified
/// itself in this run of the publisher, in first-seen order — the labels
/// [`skip_label_belongs_to`] pairs with it.
pub(crate) fn entry_skip_reasons(
    ctx: &anodizer_core::context::Context,
    publisher: &str,
) -> Vec<String> {
    ctx.skip_memento
        .current_run()
        .into_iter()
        .filter(|e| skip_label_belongs_to(&e.stage, publisher))
        .map(|e| e.reason)
        .collect()
}

/// What a publisher's run earned aside from the entries that disqualified
/// themselves — the aggregate answer [`evaluate_entry_skips`] needs to rank
/// the terminal outcomes against each other.
pub(crate) enum RunLanding {
    /// Something reached the publisher's remote.
    Landed,
    /// Nothing published, and the run had entries that could have published.
    NothingLanded,
    /// Nothing published because nothing the run configured applied at all —
    /// the reason that outranks entries disqualifying themselves.
    NothingApplicable,
}

impl RunLanding {
    /// The outcome of a publisher with no aggregate applicability of its own:
    /// it either put something at its remote or it did not.
    pub(crate) fn from_landed(landed: bool) -> Self {
        if landed {
            Self::Landed
        } else {
            Self::NothingLanded
        }
    }
}

/// Report the entries a publisher disqualified this run, and answer how many
/// there were. `landing` says what the run earned aside from those entries;
/// `total` is how many entries it iterated.
///
/// A misconfigured entry is impossible to miss, and the report never lies
/// about what was published:
///
/// - nothing published — the publisher is skipped with the joined reasons and
///   records [`anodizer_core::SkipReason::EntriesSkipped`];
/// - something published — the terminal outcome is left alone (a rollback and
///   the published accounting must still see the work the run really did) and
///   the reasons are reported alongside it as a skip count.
///
/// A publisher that already recorded a more specific terminal outcome keeps
/// it: `NotApplicable` and `AlreadyPublished` answer *why* nothing published,
/// where `EntriesSkipped` only says that entries disqualified themselves.
/// The reasons are still reported in that case, as the skip-count line.
pub(crate) fn evaluate_entry_skips(
    ctx: &mut anodizer_core::context::Context,
    log: &anodizer_core::log::StageLogger,
    publisher: &str,
    landing: RunLanding,
    total: usize,
) -> usize {
    let reasons = entry_skip_reasons(ctx, publisher);
    // A dry run pushes nothing, so an entry that reached its would-publish
    // line counts as published: the real run would have published it.
    let landing = match landing {
        RunLanding::NothingLanded if ctx.take_dry_run_publish(publisher) => RunLanding::Landed,
        other => {
            ctx.take_dry_run_publish(publisher);
            other
        }
    };
    // The precedence between the two terminal reasons is a function of the
    // landing and the reasons, never of the order two statements are written
    // in: nothing-applicable answers WHY nothing published, where entries-skipped
    // only says that entries disqualified themselves.
    // Work a workspace's `skip:` left out answers why nothing published
    // ahead of nothing-applicable; an entry that disqualified itself is a
    // defect of its own and keeps its reason.
    let left_out = !ctx.workspace_left_out.is_empty();
    let outcome = match landing {
        RunLanding::NothingApplicable if left_out => {
            Some(anodizer_core::SkipReason::WorkspaceSkipped)
        }
        RunLanding::NothingApplicable => Some(anodizer_core::SkipReason::NotApplicable),
        RunLanding::NothingLanded if !reasons.is_empty() => {
            Some(anodizer_core::SkipReason::EntriesSkipped)
        }
        RunLanding::NothingLanded if left_out => Some(anodizer_core::SkipReason::WorkspaceSkipped),
        RunLanding::NothingLanded | RunLanding::Landed => None,
    };
    let recorded = outcome.filter(|_| ctx.pending_outcome.is_none());
    if let Some(reason) = recorded {
        ctx.record_publisher_outcome(anodizer_core::PublisherOutcome::Skipped(reason));
    }
    let recorded_entries_skipped = recorded == Some(anodizer_core::SkipReason::EntriesSkipped);
    if reasons.is_empty() {
        return 0;
    }
    // Two entries failing the same way are one thing to fix, so the joined
    // line names the defect once — the entries themselves are already named
    // one per line. The COUNT stays per-entry.
    let mut distinct: Vec<&str> = Vec::new();
    for reason in &reasons {
        if !distinct.contains(&reason.as_str()) {
            distinct.push(reason);
        }
    }
    let joined = distinct.join(", ");
    // A reason is reported whatever outcome the run recorded. The per-entry
    // lines are gated by `--show-skipped`, so an outcome that pre-empted
    // `EntriesSkipped` (`AlreadyPublished`, nothing-applicable) used to leave
    // the misconfigured entries with no reason anywhere at default verbosity.
    if recorded_entries_skipped {
        log.status(&format!("skipping {publisher} — {joined}"));
    } else {
        // A top-level entry gated off for one crate and run for another is
        // one entry with one skip, so the line counts skips, not entries.
        log.status(&format!(
            "{publisher} recorded {} over {} — {joined}",
            count_noun(reasons.len(), "skip", "skips"),
            count_noun(total, "entry", "entries"),
        ));
    }
    reasons.len()
}

/// Resolve the effective list of crates a per-crate publisher should
/// iterate over.
///
/// - When `ctx.options.selected_crates` is non-empty: returns those names
///   verbatim (operator passed `--crate` and the run honors that scope).
/// - When `ctx.options.selected_crates` is empty: returns every crate in
///   the full crate universe (top-level + workspace crates) for which
///   `is_per_crate_configured` returns true. Uses
///   [`anodizer_core::config::Config::crate_universe`] so workspace-only
///   crates carrying a publisher block are not silently skipped — they are
///   visible under `--all` and must be equally visible in this
///   implicit-all path.
pub(crate) fn effective_publish_crates(
    ctx: &anodizer_core::context::Context,
    is_per_crate_configured: impl Fn(&anodizer_core::context::Context, &str) -> bool,
) -> Vec<String> {
    if !ctx.options.selected_crates.is_empty() {
        return ctx.options.selected_crates.clone();
    }
    ctx.config
        .crate_universe()
        .into_iter()
        .filter(|c| is_per_crate_configured(ctx, &c.name))
        .map(|c| c.name.clone())
        .collect()
}

/// Run a per-crate publisher body with the crate's OWN version/name/tag
/// template vars in scope, restoring the prior scope afterward.
///
/// Every per-crate publisher (`winget`, `scoop`, `krew`, `homebrew`, `nix`,
/// `aur`, `aur_source`, `chocolatey`) renders the crate's version into the
/// manifest it pushes. `Context::populate_git_vars` derives the global
/// `Version`/`Tag`/`ProjectName` from the FIRST crate's tag, so in workspace
/// per-crate INDEPENDENT-version mode every sibling would inherit the first
/// crate's version — an irreversible broken publish (each crate's manifest
/// carrying the wrong version). Wrapping the publish call in
/// [`anodizer_core::crate_scope::with_crate_scope`] re-scopes the vars to
/// THIS crate's own tag for the duration of `body`, so each manifest renders
/// under its own version. In single-crate / workspace-lockstep mode the
/// per-crate tag resolves to the same version the global context already
/// carries, so behavior is identical.
///
/// Fails loud when `crate_name` is absent from the crate universe, or when
/// the crate has no resolvable tag matching its `tag_template`: a per-crate
/// emission stamped with the wrong (first-crate) version ships a broken
/// artifact, so the error must be reported locally.
///
/// `resolve_tag` is the per-crate tag source — production passes
/// [`anodizer_core::crate_scope::resolve_crate_tag`]; tests inject a
/// fixed-tag closure so the version dimension can be exercised without a git
/// fixture.
pub(crate) fn with_published_crate_scope<T>(
    ctx: &mut anodizer_core::context::Context,
    crate_name: &str,
    resolve_tag: &dyn Fn(
        &anodizer_core::context::Context,
        &anodizer_core::config::CrateConfig,
    ) -> Option<String>,
    body: impl FnOnce(&mut anodizer_core::context::Context) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    // Cloned (not borrowed) because `body` takes `ctx` mutably while the
    // scope guard still needs the crate's tag template.
    let crate_cfg = ctx.config.find_crate(crate_name).cloned().ok_or_else(|| {
        anyhow::anyhow!(
            "publish: crate '{crate_name}' selected for a per-crate emission \
                 is not present in the crate universe"
        )
    })?;
    anodizer_core::crate_scope::with_crate_scope(ctx, &crate_cfg, resolve_tag, body)
}

/// Hand the dispatcher what a failing `run` had already committed.
///
/// A publisher that handles several entries (crates, objects, taps) can push
/// the first and fail on the second. Its `Err` return carries no evidence,
/// so without this the pushed entry is missing from the run report and
/// `anodizer tag rollback` leaves it live. On `Err`, `committed` builds the
/// evidence for what was pushed so far; it is recorded as pending evidence,
/// which dispatch attaches to the `Failed` row. `None` — nothing was
/// committed — records nothing, and the row is not replayed.
pub(crate) fn keep_committed_on_failure<T>(
    ctx: &mut anodizer_core::context::Context,
    result: anyhow::Result<T>,
    committed: impl FnOnce(&anodizer_core::context::Context) -> Option<anodizer_core::PublishEvidence>,
) -> anyhow::Result<T> {
    if result.is_err()
        && let Some(evidence) = committed(ctx)
    {
        ctx.record_pending_evidence(evidence);
    }
    result
}

/// Resolve one open-PR probe target per crate, each inside that crate's own
/// published-version scope so the probed version matches what the crate would
/// actually publish under independent-version workspaces.
///
/// `None` from `build` means that entry's coordinates are unresolvable, which
/// collapses the whole probe to `None`: a publisher that skipped `run()` on a
/// partially-resolved set would never submit the remaining entries.
pub(crate) fn collect_pr_reconcile_targets(
    ctx: &mut anodizer_core::context::Context,
    crate_names: &[String],
    build: impl Fn(
        &anodizer_core::context::Context,
        &str,
    ) -> anyhow::Result<Option<crate::util::PrReconcileTarget>>,
) -> anyhow::Result<Option<Vec<crate::util::PrReconcileTarget>>> {
    let mut targets = Vec::with_capacity(crate_names.len());
    for crate_name in crate_names {
        let target = with_published_crate_scope(
            ctx,
            crate_name,
            &anodizer_core::crate_scope::resolve_crate_tag,
            |ctx| build(ctx, crate_name),
        )?;
        match target {
            Some(t) => targets.push(t),
            None => return Ok(None),
        }
    }
    Ok(Some(targets))
}

/// Canonical wording for a PR-based publisher's rollback failure warn line.
///
/// PR-based rollbacks shell out to `git revert HEAD --no-edit` + `git push`.
/// The dominant failure mode operators hit is missing-credentials: `git`
/// prints `could not read Username for 'https://github.com'` and exits
/// non-zero. The operator-facing warn line needs to name (1) the publisher
/// and target, (2) the underlying error, (3) the remote URL for manual
/// cleanup, and (4) the env var the operator should set to fix it.
///
/// Hint forms:
/// - HTTPS (homebrew / scoop / nix): pass `Some("HOMEBREW_TAP_TOKEN")` so
///   the hint reads `check $HOMEBREW_TAP_TOKEN is set in this shell or the
///   configured ANODIZER_GITHUB_TOKEN or GITHUB_TOKEN or GH_TOKEN
///   fallback` (the
///   fallback ladder is interpolated from
///   [`anodizer_core::git::github_token_env_hint`], never hand-spelled).
/// - SSH (AUR): pass `None` and the hint points at the `publish.aur.private_key`
///   resolution + `GIT_SSH_COMMAND` env var (AUR has no env-var token fallback).
pub(crate) fn rollback_failure_warning_msg(
    publisher: &str,
    target_name: &str,
    target_url: &str,
    err: &dyn std::fmt::Display,
    env_var_hint: Option<&str>,
) -> String {
    let hint = match env_var_hint {
        Some(name) => format!(
            "; check ${} is set in this shell or the configured {} fallback",
            name,
            anodizer_core::git::github_token_env_hint()
        ),
        None => String::from(
            "; check publish.aur.private_key resolves to a usable key and \
             $GIT_SSH_COMMAND points at it (AUR has no env-var token fallback)",
        ),
    };
    format!(
        "{publisher} revert+push failed for {target_name} ({target_url}): {err}; \
         manual cleanup required at {target_url}{hint}"
    )
}

/// Emit the boilerplate for a top-level publisher struct: a struct with
/// `Option<bool>` override fields, `new()` / `Default`, `with_overrides()`,
/// and an **inherent impl** carrying associated constants for `name`, `group`,
/// `required`, and `rollback_scope_needed` plus a `resolved_required()`
/// helper that combines the config override with `PUBLISHER_REQUIRED`.
///
/// The constants live on an inherent impl because Rust requires
/// a trait impl to live in a single `impl Trait for Type { ... }` block,
/// so `name`/`group`/`required`/`rollback_scope_needed` cannot be split
/// (constants) away from `run`/`rollback`/`preflight` (per-publisher
/// bodies). So the macro places the constants on the struct itself
/// and each publisher's `impl Publisher for $struct { ... }` block just
/// forwards to them.
///
/// `with_overrides(required, retain)` passes config-level `Option<bool>`
/// values into the struct. `None` falls through to the built-in defaults;
/// `Some(v)` overrides. `resolved_required(&self)` and
/// `resolved_retain_on_rollback(&self)` perform the resolution so the override
/// logic lives in exactly one place.
///
/// Usage:
/// ```ignore
/// simple_publisher!(MyPublisher, "my", Group::Assets, false, Some("scope"));
/// impl anodizer_core::Publisher for MyPublisher {
///     fn name(&self) -> &str { Self::PUBLISHER_NAME }
///     fn group(&self) -> anodizer_core::PublisherGroup { Self::PUBLISHER_GROUP }
///     fn required(&self) -> bool { Self::resolved_required(self) }
///     fn rollback_scope_needed(&self) -> Option<&'static str> { Self::ROLLBACK_SCOPE }
///     fn run(&self, ctx: &mut Context) -> anyhow::Result<PublishEvidence> { ... }
///     fn rollback(&self, ctx: &mut Context, ev: &PublishEvidence) -> anyhow::Result<()> { ... }
///     fn preflight(&self, ctx: &Context) -> anyhow::Result<PreflightCheck> { ... }
/// }
/// ```
macro_rules! simple_publisher {
    (
        $struct_name:ident,
        $name_str:expr,
        $group_expr:expr,
        $required:expr,
        $rollback_scope:expr $(,)?
    ) => {
        pub struct $struct_name {
            /// Config-level override for `required()`. `None` falls through to
            /// `PUBLISHER_REQUIRED`; `Some(v)` overrides it.
            required_override: Option<bool>,
            /// Config-level override for `retain_on_rollback()`. `None` means
            /// the publisher participates in rollback (the default); `Some(true)`
            /// opts this publisher out of rollback so its successful work is left
            /// in place even when the pipeline rolls back.
            retain_on_rollback_override: Option<bool>,
        }

        impl $struct_name {
            pub fn new() -> Self {
                Self {
                    required_override: None,
                    retain_on_rollback_override: None,
                }
            }

            /// Construct with both config-supplied overrides.
            ///
            /// Convenience constructor for dispatch sites that read both
            /// `required` and `retain_on_rollback` from the publisher's config
            /// struct in a single call.
            pub fn with_overrides(
                required_override: Option<bool>,
                retain_on_rollback_override: Option<bool>,
            ) -> Self {
                Self {
                    required_override,
                    retain_on_rollback_override,
                }
            }

            /// Combine the config-supplied override with `PUBLISHER_REQUIRED`.
            ///
            /// The `Publisher::required()` trait impl forwards here so the
            /// override-resolution logic lives in exactly one place and a
            /// publisher cannot silently lose the override.
            pub fn resolved_required(&self) -> bool {
                self.required_override.unwrap_or(Self::PUBLISHER_REQUIRED)
            }

            /// Resolve `retain_on_rollback` from the config-supplied override.
            ///
            /// Returns `true` when the config sets `retain_on_rollback: true`,
            /// `false` otherwise (the default — rollback runs normally).
            pub fn resolved_retain_on_rollback(&self) -> bool {
                self.retain_on_rollback_override.unwrap_or(false)
            }

            /// Stable lowercase publisher identifier (see [`anodizer_core::Publisher::name`]).
            pub const PUBLISHER_NAME: &'static str = $name_str;
            /// Scheduling group (see [`anodizer_core::Publisher::group`]).
            pub const PUBLISHER_GROUP: anodizer_core::PublisherGroup = $group_expr;
            /// Built-in default for whether failure here fails the release (see [`anodizer_core::Publisher::required`]).
            pub const PUBLISHER_REQUIRED: bool = $required;
            /// OAuth / token scope rollback would need (see [`anodizer_core::Publisher::rollback_scope_needed`]).
            pub const ROLLBACK_SCOPE: Option<&'static str> = $rollback_scope;
        }

        impl Default for $struct_name {
            fn default() -> Self {
                Self::new()
            }
        }
    };
}

/// Derive the env requirement for a git/GitHub-repo-backed publisher's
/// token, mirroring `util::resolve_repo_token`'s chain: `repo.token`
/// (templated) → preferred env var → the run's GitHub token →
/// `ANODIZER_GITHUB_TOKEN` → `GITHUB_TOKEN` → `GH_TOKEN`.
///
/// Returns `None` when no env var is needed (a run GitHub token, or a
/// literal non-templated `repo.token` in config). A GitLab or Gitea run
/// token does not count: it is never sent to a GitHub repository. A
/// templated `repo.token` adds the variables it reads to the ones the chain
/// falls through to, since a template that renders blank falls through on
/// every forge, so any one of them satisfies the requirement.
pub(crate) fn repo_token_requirement(
    ctx: &anodizer_core::context::Context,
    repo: Option<&anodizer_core::config::RepositoryConfig>,
    preferred_env: Option<&str>,
) -> Option<anodizer_core::EnvRequirement> {
    use anodizer_core::env_preflight::template_env_refs;
    if crate::util::run_github_token(ctx).is_some() {
        return None;
    }
    let mut vars: Vec<String> = Vec::new();
    if let Some(tok) = repo
        .and_then(|r| r.token.as_deref())
        .filter(|t| !t.trim().is_empty())
    {
        let refs = template_env_refs(tok);
        if refs.is_empty() {
            // Literal token value in config — present by definition.
            return None;
        }
        vars.extend(refs);
    }
    if let Some(p) = preferred_env {
        vars.push(p.to_string());
    }
    vars.extend(
        anodizer_core::git::GITHUB_TOKEN_ENV_LADDER
            .iter()
            .map(|v| v.to_string()),
    );
    Some(anodizer_core::EnvRequirement::EnvAnyOf { vars })
}

/// Full requirement set for a git-repo-backed publisher: the `git` tool
/// plus either the token ladder (HTTPS pushes) or the SSH key material
/// referenced by `repo.git` (SSH pushes).
pub(crate) fn git_repo_requirements(
    ctx: &anodizer_core::context::Context,
    repo: Option<&anodizer_core::config::RepositoryConfig>,
    preferred_env: Option<&str>,
) -> Vec<anodizer_core::EnvRequirement> {
    use anodizer_core::env_preflight::template_env_refs;
    let mut out = vec![anodizer_core::EnvRequirement::Tool {
        name: "git".to_string(),
    }];
    let git_cfg = repo.and_then(|r| r.git.as_ref());
    let ssh_url = git_cfg
        .and_then(|g| g.url.as_deref())
        .is_some_and(|u| !u.is_empty());
    if ssh_url {
        // The SSH clone spawns `ssh` via git — either the default transport
        // or the `ssh -i …` GIT_SSH_COMMAND built for a configured key
        // (`clone_repo_ssh`). A custom `ssh_command` replaces that invocation
        // wholesale, so it lifts the demand — same rule as
        // `aur_ssh_requirements`.
        let custom_ssh_command = git_cfg
            .and_then(|g| g.ssh_command.as_deref())
            .is_some_and(|c| !c.is_empty());
        if !custom_ssh_command {
            out.push(anodizer_core::EnvRequirement::Tool {
                name: "ssh".to_string(),
            });
        }
        for field in [
            git_cfg.and_then(|g| g.private_key.as_deref()),
            git_cfg.and_then(|g| g.ssh_command.as_deref()),
        ]
        .into_iter()
        .flatten()
        {
            let refs = template_env_refs(field);
            if !refs.is_empty() {
                out.push(anodizer_core::EnvRequirement::EnvAllOf { vars: refs });
            }
        }
    } else if let Some(req) = repo_token_requirement(ctx, repo, preferred_env) {
        out.push(req);
    }
    out
}

/// Requirement set for an AUR-style ssh-push publisher: the `git` tool
/// plus the ssh key material referenced by `private_key` /
/// `git_ssh_command` (both templated; `{{ .Env.AUR_SSH_KEY }}` is the
/// canonical shape). A `private_key` that is exactly one env reference is
/// declared as validatable key material; composite templates degrade to a
/// presence check on the referenced vars. A configured key without a
/// custom `git_ssh_command` also demands the `ssh` binary: the clone path
/// writes the key to disk and sets `GIT_SSH_COMMAND` to an `ssh -i …`
/// invocation, which git spawns — a custom command replaces that
/// invocation wholesale, so it lifts the demand.
pub(crate) fn aur_ssh_requirements(
    private_key: Option<&str>,
    git_ssh_command: Option<&str>,
) -> Vec<anodizer_core::EnvRequirement> {
    use anodizer_core::env_preflight::{sole_env_ref, template_env_refs};
    let mut out = vec![anodizer_core::EnvRequirement::Tool {
        name: "git".to_string(),
    }];
    if let Some(pk) = private_key.filter(|v| !v.is_empty()) {
        if git_ssh_command.filter(|v| !v.is_empty()).is_none() {
            out.push(anodizer_core::EnvRequirement::Tool {
                name: "ssh".to_string(),
            });
        }
        if let Some(var) = sole_env_ref(pk) {
            out.push(anodizer_core::EnvRequirement::KeyEnv {
                kind: anodizer_core::KeyKind::SshPrivate,
                var,
            });
        } else {
            let refs = template_env_refs(pk);
            if !refs.is_empty() {
                out.push(anodizer_core::EnvRequirement::EnvAllOf { vars: refs });
            }
        }
    } else if let Some(cmd) = git_ssh_command.filter(|v| !v.is_empty()) {
        let refs = template_env_refs(cmd);
        if !refs.is_empty() {
            out.push(anodizer_core::EnvRequirement::EnvAllOf { vars: refs });
        }
    }
    out
}

/// True when `repo` opts into PR-based publishing — the same
/// `pull_request.enabled == Some(true)` gate `maybe_submit_pr` dispatches
/// on, so advisory `gh` recommendations track exactly the configs that
/// would reach the gh-CLI transport.
pub(crate) fn pull_request_enabled(repo: Option<&anodizer_core::config::RepositoryConfig>) -> bool {
    repo.and_then(|r| r.pull_request.as_ref())
        .and_then(|pr| pr.enabled)
        .unwrap_or(false)
}

/// Requirement for a secret resolved as "templated config value, else the
/// env vars `fallback_env` in order" ([`Context::config_or_env_secret`](anodizer_core::context::Context::config_or_env_secret)
/// and [`resolve_token_with_ladder`]): nothing when the config holds a
/// literal, any one of the fallback vars when the config value is absent or
/// blank, and any one of the config value's `{{ .Env.X }}` references or the
/// fallback vars when it is templated, since a template that renders blank
/// falls through to them.
pub(crate) fn secret_requirement(
    config_value: Option<&str>,
    fallback_env: &[&str],
) -> Option<anodizer_core::EnvRequirement> {
    let mut vars = match config_value.filter(|v| !v.trim().is_empty()) {
        Some(v) => {
            let refs = anodizer_core::env_preflight::template_env_refs(v);
            if refs.is_empty() {
                return None;
            }
            refs
        }
        None => Vec::new(),
    };
    vars.extend(fallback_env.iter().map(|v| v.to_string()));
    Some(anodizer_core::EnvRequirement::EnvAnyOf { vars })
}

/// Resolve a publisher upload token from a configured (templated) value plus
/// an ordered env-var fallback ladder.
///
/// Precedence: the `configured` value rendered through
/// [`crate::util::render_secret`] when it renders non-blank, else the first
/// env var in `env_ladder` with a non-blank value, else an empty string (the
/// caller reports a clear "missing token" error). Every value is trimmed,
/// and an empty or whitespace-only value falls through to the next rung. A
/// `configured` template that does not render is an error naming `field`.
pub(crate) fn resolve_token_with_ladder(
    ctx: &anodizer_core::context::Context,
    configured: Option<&str>,
    field: &str,
    env_ladder: &[&str],
) -> anyhow::Result<String> {
    if let Some(raw) = configured {
        let rendered = crate::util::render_secret(ctx, field, raw)?;
        if !rendered.is_empty() {
            return Ok(rendered);
        }
    }
    let env = ctx.env_source();
    Ok(env_ladder
        .iter()
        .find_map(|var| {
            env.var(var)
                .as_deref()
                .and_then(anodizer_core::git::non_blank_token)
        })
        .unwrap_or_default())
}

/// True when `target` is admitted by an optional `targets:` allowlist: an
/// absent (`None`) or empty allowlist admits every target; otherwise only
/// triples listed in it. Shared by the npm and pypi per-target publishers so
/// their `targets:` filter has one definition.
pub(crate) fn target_in_allowlist(allowlist: Option<&Vec<String>>, target: &str) -> bool {
    match allowlist.filter(|l| !l.is_empty()) {
        None => true,
        Some(list) => list.iter().any(|t| t == target),
    }
}

/// Distinct target triples a crate's builds actually produce. Thin wrapper
/// over the build-planning SSOT
/// ([`anodizer_core::build_plan::crate_target_list`]) so the npm and pypi
/// `targets:` / platform-tag collision checks see the exact universe the build
/// planner will emit — including the synthesized default build a crate with no
/// explicit `builds:` block gets from its `src/main.rs`, which a direct
/// `c.builds` read would miss (reporting an empty universe and false-blocking
/// the release).
pub(crate) fn crate_build_targets(
    ctx: &anodizer_core::context::Context,
    c: &anodizer_core::config::CrateConfig,
) -> Vec<String> {
    anodizer_core::build_plan::crate_target_list(c, &ctx.config.effective_default_targets(), |_| {
        false
    })
}

/// Config-time validation for a per-target publisher's `targets:` allowlist:
/// every listed triple must be produced by at least one build in the
/// `ids`-filtered crate universe, otherwise the allowlist would filter the
/// publisher down to nothing on a triple the release never emits — a silent
/// no-op that almost always signals a typo. `publisher` labels the error
/// (`"npm"` / `"pypi"`). Returns [`PreflightCheck::Pass`] when the allowlist is
/// unset or fully satisfied.
///
/// An explicit empty list (`targets: []`) is a config mistake — it reads as
/// "publish nothing" yet the runtime filter treats it as unset and publishes
/// everything, contradicting the field's "when set, only these" contract — so
/// it is a Blocker directing the operator to omit the field instead.
///
/// [`PreflightCheck::Pass`]: anodizer_core::PreflightCheck::Pass
pub(crate) fn targets_allowlist_check(
    ctx: &anodizer_core::context::Context,
    targets: Option<&Vec<String>>,
    ids: Option<&Vec<String>>,
    publisher: &str,
) -> anodizer_core::PreflightCheck {
    use anodizer_core::PreflightCheck;
    let targets = match targets {
        None => return PreflightCheck::Pass,
        Some(t) if t.is_empty() => {
            return PreflightCheck::Blocker(format!(
                "{publisher}: targets: is empty — omit the field to publish all \
                 targets, or list at least one target triple"
            ));
        }
        Some(t) => t,
    };
    let mut universe: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for c in ctx.config.crate_universe() {
        let selected = match ids {
            Some(ids) => ids.iter().any(|id| id == &c.name),
            None => true,
        };
        if !selected {
            continue;
        }
        universe.extend(crate_build_targets(ctx, c));
    }
    let mut unknown: Vec<&str> = targets
        .iter()
        .filter(|t| !universe.contains(t.as_str()))
        .map(String::as_str)
        .collect();
    unknown.sort_unstable();
    unknown.dedup();
    if unknown.is_empty() {
        return PreflightCheck::Pass;
    }
    let list = unknown
        .iter()
        .map(|t| format!("'{t}'"))
        .collect::<Vec<_>>()
        .join(", ");
    PreflightCheck::Blocker(format!(
        "{publisher}: targets: lists {list} which no selected build produces — \
         remove the entry or add a matching build target",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The reasons reach the run log even when the publisher already
    /// recorded a different terminal outcome. The per-entry lines are gated
    /// by `--show-skipped`, so without this line a misconfigured entry leaves
    /// nothing but a bare count in the summary table.
    #[test]
    fn a_pre_recorded_outcome_still_reports_the_entry_reasons() {
        let (log, capture) = anodizer_core::log::StageLogger::with_capture(
            "publish",
            anodizer_core::log::Verbosity::Normal,
        );
        let mut ctx = anodizer_core::test_helpers::TestContextBuilder::new().build();
        ctx.record_publisher_outcome(anodizer_core::PublisherOutcome::Skipped(
            anodizer_core::SkipReason::AlreadyPublished,
        ));
        ctx.remember_skip("uploads", "half", "username set but no password");

        let skipped = evaluate_entry_skips(&mut ctx, &log, "uploads", RunLanding::NothingLanded, 2);

        assert_eq!(skipped, 1);
        let status: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
        assert!(
            status
                .iter()
                .any(|m| m.contains("uploads recorded 1 skip over 2 entries")
                    && m.contains("username set but no password")),
            "the reason must be reported whatever outcome was recorded; got: {status:?}"
        );
    }

    /// A dry run pushes nothing. An entry that reached its would-publish
    /// line is what the real run publishes, so the run reads as published and
    /// the other entries' reasons go on the skip-count line; a run where no
    /// entry got that far still records `EntriesSkipped`. The mark is read
    /// once, so a later publish pass starts without it.
    #[test]
    fn a_dry_run_that_would_publish_an_entry_reads_as_landed() {
        let (log, capture) = anodizer_core::log::StageLogger::with_capture(
            "publish",
            anodizer_core::log::Verbosity::Normal,
        );
        let mut ctx = anodizer_core::test_helpers::TestContextBuilder::new()
            .dry_run(true)
            .build();
        ctx.remember_skip("nix", "alpha", "repository.name is not set");
        ctx.note_dry_run_publish("nix");

        evaluate_entry_skips(&mut ctx, &log, "nix", RunLanding::NothingLanded, 2);

        assert!(ctx.pending_outcome.is_none(), "{:?}", ctx.pending_outcome);
        let status: Vec<String> = capture.all_messages().into_iter().map(|(_, m)| m).collect();
        assert!(
            status
                .iter()
                .any(|m| m == "nix recorded 1 skip over 2 entries — repository.name is not set"),
            "{status:?}"
        );

        evaluate_entry_skips(&mut ctx, &log, "nix", RunLanding::NothingLanded, 2);
        assert_eq!(
            ctx.pending_outcome,
            Some(anodizer_core::PublisherOutcome::Skipped(
                anodizer_core::SkipReason::EntriesSkipped
            )),
            "with no would-publish mark the pass records the entries skipped"
        );
    }

    /// A publisher whose own name is prefixed by a neighbour's is not
    /// covered by that neighbour. The rule that pairs a label with an
    /// evaluator is the rule that collects it, so a `homebrew-core` skip that
    /// reaches no `evaluate_entry_skips` call of its own is reported by no
    /// one, and homebrew's call does not appear to cover it.
    #[test]
    fn a_publisher_named_like_a_sub_label_is_not_covered_by_its_neighbours_evaluator() {
        assert!(
            !skip_label_belongs_to("homebrew-core", "homebrew"),
            "homebrew-core is a publisher token of its own; homebrew's sub-labels are homebrew-cask"
        );
        let ctx = anodizer_core::test_helpers::TestContextBuilder::new().build();
        ctx.remember_skip("homebrew-core", "widget", "no formula path");
        assert!(
            entry_skip_reasons(&ctx, "homebrew").is_empty(),
            "homebrew must not collect a neighbouring publisher's skips"
        );
    }

    /// The exclusion is scoped to publisher tokens: a genuine sub-label still
    /// resolves to the publisher that owns it, so an over-broad rule drops
    /// `homebrew-cask` skips without reporting them.
    #[test]
    fn a_genuine_sub_label_still_resolves_to_its_publisher() {
        assert!(
            skip_label_belongs_to("homebrew-cask", "homebrew"),
            "homebrew-cask is homebrew's own sub-label"
        );
        let ctx = anodizer_core::test_helpers::TestContextBuilder::new().build();
        ctx.remember_skip("homebrew-cask", "widget", "no cask repository");
        assert_eq!(
            entry_skip_reasons(&ctx, "homebrew"),
            vec!["no cask repository".to_string()],
            "a sub-label's skips belong to the publisher that owns it"
        );
    }

    /// A stage that is itself a publisher is not a sub-label of the
    /// publisher whose name prefixes it. `homebrew-cask` is homebrew's own
    /// sub-label, but `homebrew-core` is a separate publisher, so its entry
    /// skips must stay in its own skip line, count and outcome.
    #[test]
    fn an_entry_skip_stays_with_the_publisher_whose_name_it_carries() {
        let ctx = anodizer_core::test_helpers::TestContextBuilder::new().build();
        ctx.remember_skip("homebrew-cask", "widget", "no cask repository");
        ctx.remember_skip("homebrew-core", "widget", "no formula path");
        ctx.remember_skip("homebrew", "gadget", "no tap repository");

        assert_eq!(
            entry_skip_reasons(&ctx, "homebrew"),
            vec![
                "no cask repository".to_string(),
                "no tap repository".to_string()
            ],
            "homebrew-core is a publisher of its own; its skips stay out of homebrew's list"
        );
        assert_eq!(
            entry_skip_reasons(&ctx, "homebrew-core"),
            vec!["no formula path".to_string()],
            "a publisher keeps the skips recorded under its own name"
        );
    }

    /// Every string literal inside one call's OWN argument list, `tail`
    /// starting just after its opening parenthesis. Bounded by the call's
    /// parentheses, never by a line count — a lookahead that runs past the
    /// closing paren attributes the next statement's literal to this call,
    /// which is how the helper DEFINITIONS' parameter names were being picked up.
    fn literal_arguments(tail: &str) -> Vec<String> {
        let mut depth = 1usize;
        let mut chars = tail.char_indices();
        let mut lit_start = None;
        let mut out = Vec::new();
        while let Some((i, c)) = chars.next() {
            if let Some(start) = lit_start {
                match c {
                    '\\' => {
                        chars.next();
                    }
                    '"' => {
                        out.push(tail[start..i].to_string());
                        lit_start = None;
                    }
                    _ => {}
                }
                continue;
            }
            match c {
                '"' => lit_start = Some(i + 1),
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
        }
        out
    }

    /// The publisher/stage label a call site passes: the FIRST literal in its
    /// argument list.
    fn first_literal_argument(tail: &str) -> Option<String> {
        literal_arguments(tail).into_iter().next()
    }

    /// The reason a `record_entry_skip` call files: the LAST literal, after the
    /// publisher and the entry label.
    fn last_literal_argument(tail: &str) -> Option<String> {
        literal_arguments(tail).pop()
    }

    /// The label extractor must stop at the call's own closing parenthesis.
    /// A line-counted lookahead reads the NEXT statement's literal when the
    /// call passes none, which attributes an unrelated string to a publisher —
    /// a guard whose attribution can be wrong is the same class as a guard
    /// that cannot fail.
    #[test]
    fn the_label_extractor_stops_at_the_calls_own_arguments() {
        assert_eq!(
            first_literal_argument("ctx, \"homebrew\", entry)").as_deref(),
            Some("homebrew")
        );
        // A call passing no literal yields none, even though a literal sits
        // two lines below it.
        assert_eq!(
            first_literal_argument("ctx, publisher, entry)\n        log.status(\"unrelated\");"),
            None
        );
        // A nested call's literal still belongs to this call's argument list.
        assert_eq!(
            first_literal_argument("ctx, name_of(\"scoop\"), entry)").as_deref(),
            Some("scoop")
        );
    }

    /// Read the crate's production sources and pair the two halves of the
    /// entry-skip contract: a publisher that can disqualify one entry must
    /// also evaluate its skips at the end of the run, or a misconfigured
    /// entry reads as a successful publisher in the run summary. A new
    /// entry-skipping publisher fails this until its `run()` calls
    /// `evaluate_entry_skips`.
    ///
    /// The pairing is [`skip_label_belongs_to`] — the same rule
    /// [`entry_skip_reasons`] collects by, so a label this accepts as covered
    /// really is the label that publisher collects.
    #[test]
    fn every_entry_skipping_publisher_evaluates_its_skips() {
        let files = anodizer_core::test_helpers::test_sources::rust_sources(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        );

        fn labels(sources: &[(std::path::PathBuf, String)], call: &str) -> Vec<String> {
            let mut out = Vec::new();
            for (_, text) in sources {
                for (idx, _) in text.match_indices(call) {
                    if let Some(lit) = first_literal_argument(&text[idx + call.len()..]) {
                        out.push(lit);
                    }
                }
            }
            out.sort();
            out.dedup();
            out
        }

        // Inline `#[cfg(test)]` modules are cut so this test's own mentions of
        // the call names are not read as call sites.
        let sources: Vec<(std::path::PathBuf, String)> = files
            .into_iter()
            .map(|p| {
                let text = std::fs::read_to_string(&p).expect("readable source");
                let prod =
                    anodizer_core::test_helpers::test_sources::production_half(&text).to_string();
                (p, prod)
            })
            .collect();
        let mut skipping = labels(&sources, "absorb_entry_skip(");
        skipping.extend(labels(&sources, "record_entry_skip("));
        skipping.sort();
        skipping.dedup();
        let evaluated = labels(&sources, "evaluate_entry_skips(");

        assert!(
            !skipping.is_empty() && !evaluated.is_empty(),
            "the scan found no call sites: skipping={skipping:?} evaluated={evaluated:?}"
        );
        for stage in &skipping {
            assert!(
                evaluated.iter().any(|p| skip_label_belongs_to(stage, p)),
                "publisher '{stage}' records entry skips but never calls \
                 evaluate_entry_skips; evaluated={evaluated:?}"
            );
        }
    }

    /// An entry-skip reason names the DEFECT only. `record_entry_skip`
    /// renders `skipped <publisher> for '<label>' — <reason>` and
    /// `evaluate_entry_skips` prefixes its joined line with the publisher, so
    /// a reason that repeats either produces `skipped uploads for 'half' —
    /// uploads: 'half' has username set but no password`.
    #[test]
    fn no_entry_skip_reason_repeats_the_publisher_token() {
        use anodizer_core::test_helpers::test_sources::{production_half, rust_sources};

        let tokens: Vec<&str> = anodizer_core::PublisherKind::all()
            .map(|k| k.token())
            .collect();
        let mut raised = 0usize;
        let mut recorded = 0usize;
        let mut offenders = Vec::new();
        let mut check = |path: &std::path::Path, reason: String, counter: &mut usize| {
            *counter += 1;
            if let Some(token) = tokens.iter().find(|t| reason.starts_with(&format!("{t}:"))) {
                offenders.push(format!("{}: {token}: …", path.display()));
            }
        };
        for path in rust_sources(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src")) {
            let text = std::fs::read_to_string(&path).expect("readable source");
            let prod = production_half(&text);
            // `entry_skip(` is also the tail of `record_entry_skip(` and
            // `absorb_entry_skip(`, whose first literal is the publisher token
            // — counting those inflates the population with hits that can
            // never offend.
            for (idx, _) in prod.match_indices("entry_skip(") {
                if prod[..idx]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_')
                {
                    continue;
                }
                let Some(reason) = first_literal_argument(&prod[idx + "entry_skip(".len()..])
                else {
                    continue;
                };
                check(&path, reason, &mut raised);
            }
            // A recorded skip takes the reason LAST, after the publisher and
            // the entry label.
            for (idx, _) in prod.match_indices("record_entry_skip(") {
                let Some(reason) = last_literal_argument(&prod[idx + "record_entry_skip(".len()..])
                else {
                    continue;
                };
                check(&path, reason, &mut recorded);
            }
        }
        assert!(
            raised >= 10,
            "the raised entry_skip population shrank to {raised}; a rename \
             likely slipped the scan"
        );
        assert!(
            recorded >= 4,
            "the recorded entry-skip population shrank to {recorded}; a rename \
             likely slipped the scan"
        );
        assert!(
            offenders.is_empty(),
            "these entry-skip reasons restate the publisher the skip line \
             already names; keep only the defect text:\n{}",
            offenders.join("\n")
        );
    }

    /// A missing `repository:` disqualifies ONE entry, never the run: every
    /// per-entry publisher turns it into an entry skip.
    ///
    /// `every_entry_skipping_publisher_evaluates_its_skips` cannot see this —
    /// it pairs recording with evaluating, and a publisher that raises a hard
    /// error records nothing at all. That is the hole krew and scoop sat in:
    /// one crate without `repository:` aborted the publisher with `?`, so
    /// every crate after it in `selected` never published.
    ///
    /// The rule is per function body: where `resolve_repo_owner_name` is
    /// turned into an error at all, that error is an `entry_skip`.
    #[test]
    fn no_publisher_turns_a_missing_repository_into_a_hard_error() {
        use anodizer_core::test_helpers::test_sources::{
            function_bodies, production_half, rust_sources,
        };

        // The one block-level `repository:` in the workspace. schemastore
        // publishes a single fork for the whole run with no per-crate entries,
        // so there is no sibling entry a hard error could strand.
        const BLOCK_LEVEL: &str = "schemastore";

        let mut checked = 0usize;
        let mut offenders = Vec::new();
        for path in rust_sources(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src")) {
            if path.to_string_lossy().contains(BLOCK_LEVEL) {
                continue;
            }
            let text = std::fs::read_to_string(&path).expect("readable source");
            for body in function_bodies(production_half(&text)) {
                for (at, _) in body.match_indices("resolve_repo_owner_name(") {
                    checked += 1;
                    // One statement, from the call to the `;` that ends it —
                    // an `ok_or_else` further down the same function belongs
                    // to a different value.
                    let end = body[at..].find(';').map_or(body.len(), |e| at + e);
                    let statement = &body[at..end];
                    // `ok_or_else` is the only shape that manufactures an
                    // error here; `if let Some` / `let … else` already skip.
                    if !statement.contains("ok_or_else(") || statement.contains("entry_skip(") {
                        continue;
                    }
                    let name = body.lines().next().unwrap_or_default().trim().to_string();
                    offenders.push(format!("{}: {name}", path.display()));
                }
            }
        }
        assert!(
            checked >= 19,
            "the resolve_repo_owner_name population shrank to {checked}; a rename \
             likely slipped the scan"
        );
        assert!(
            offenders.is_empty(),
            "these sites fail the whole publisher when one entry has no \
             `repository:`, stranding every entry after it; raise an \
             `entry_skip` instead:\n{}",
            offenders.join("\n")
        );
    }

    /// A publisher that can write part of its work and then fail must leave
    /// a record of that part: the `Failed` row's evidence is the only thing
    /// `anodizer tag rollback` has to find it by. Every `Publisher::run` in
    /// the workspace either hands the committed part over on its failure
    /// path or is listed here with the reason it has none.
    #[test]
    fn every_publisher_run_keeps_its_committed_work_on_failure() {
        use anodizer_core::test_helpers::test_sources::production_corpus;

        // How a failure path hands committed work to the row: pending
        // evidence beside the `Err` (directly or through the helper), or an
        // `Ok(evidence)` with a recorded `Failed` outcome.
        const HANDS_OVER: [&str; 4] = [
            "keep_committed_on_failure(",
            "record_pending_evidence(",
            "record_publisher_outcome(",
            "take_pending_evidence(",
        ];
        // A target list read from the whole configuration names every
        // configured destination, pushed or not, so evidence built from one
        // sends a rollback into repositories the run never wrote to. Each
        // publisher's evidence is built from what it pushed; the two calls
        // left are named with the reason they are not that defect.
        const WHOLE_CONFIG_READS_OK: [(&str, &str, &str); 2] = [
            (
                "aur_source/publisher.rs",
                "collect_aur_source_top_level_targets(ctx)",
                "a snapshot indexed by the entries that pushed; nothing enters the evidence unindexed",
            ),
            (
                "stage-release/src/publisher.rs",
                "collect_release_targets(ctx)",
                "the success path only: the stage wrote every active crate's release, and the failure path reads `releases_written`",
            ),
        ];
        const EXEMPT: [(&str, &str); 4] = [
            (
                "stage-publish/src/testing.rs",
                "test doubles behind the `test-support` feature; they publish nothing",
            ),
            (
                "gemfury/publisher.rs",
                "deletes the packages it pushed before returning the error",
            ),
            (
                "mcp/publisher.rs",
                "one registry POST; nothing exists until it succeeds",
            ),
            (
                "schemastore/mod.rs",
                "one pull request; nothing exists until it is opened",
            ),
        ];

        let mut handing_over = 0usize;
        let mut exempt_seen = Vec::new();
        let mut offenders = Vec::new();
        let mut whole_config_seen = Vec::new();
        let mut whole_config_offenders = Vec::new();
        for source in production_corpus() {
            let shown = source.path.to_string_lossy().replace('\\', "/");
            for body in &source.bodies {
                let Some((header, _)) = body.split_once('{') else {
                    continue;
                };
                // The trait's own declaration has no body to ask.
                if !header.trim_start().starts_with("fn run(")
                    || !header.contains("PublishEvidence>")
                    || header.contains(';')
                {
                    continue;
                }
                if let Some((file, _)) = EXEMPT.iter().find(|(file, _)| shown.ends_with(file)) {
                    if !exempt_seen.contains(file) {
                        exempt_seen.push(*file);
                    }
                } else if HANDS_OVER.iter().any(|marker| body.contains(marker)) {
                    handing_over += 1;
                } else {
                    offenders.push(shown.clone());
                }
                for (at, _) in body.match_indices("collect_") {
                    let call = &body[at..];
                    let Some(open) = call.find('(') else {
                        continue;
                    };
                    let name = &call[..open];
                    if !name.ends_with("targets")
                        || !call[open + 1..].trim_start().starts_with("ctx")
                        || call[open + 1..]
                            .trim_start()
                            .trim_start_matches("ctx")
                            .starts_with(',')
                    {
                        continue;
                    }
                    let spelled = format!("{name}(ctx)");
                    match WHOLE_CONFIG_READS_OK
                        .iter()
                        .find(|(file, read, _)| shown.ends_with(file) && *read == spelled)
                    {
                        Some((file, _, _)) => {
                            if !whole_config_seen.contains(file) {
                                whole_config_seen.push(*file);
                            }
                        }
                        None => whole_config_offenders.push(format!("{shown}: {spelled}")),
                    }
                }
            }
        }
        assert!(
            whole_config_offenders.is_empty(),
            "these publishers read a target list from the whole configuration \
             inside `run`, so their evidence can name a destination the run \
             never pushed to; build the evidence from what was pushed, or name \
             the call in WHOLE_CONFIG_READS_OK with the reason:\n{}",
            whole_config_offenders.join("\n")
        );
        whole_config_seen.sort_unstable();
        let mut whole_config = WHOLE_CONFIG_READS_OK.map(|(file, _, _)| file);
        whole_config.sort_unstable();
        assert_eq!(
            whole_config_seen, whole_config,
            "every whole-configuration read named must still exist"
        );
        assert!(
            offenders.is_empty(),
            "these publishers return an error without recording what they had \
             already published, so a rollback cannot find it; wrap the failing \
             call in `keep_committed_on_failure`, or list the publisher in \
             EXEMPT with the reason nothing can be left behind:\n{}",
            offenders.join("\n")
        );
        exempt_seen.sort_unstable();
        let mut exempt = EXEMPT.map(|(file, _)| file);
        exempt.sort_unstable();
        assert_eq!(
            exempt_seen, exempt,
            "every exemption must still match a publisher"
        );
        assert_eq!(
            handing_over, 19,
            "the publisher population changed; a rename likely slipped the scan"
        );
    }

    #[test]
    fn keep_committed_on_failure_records_only_on_an_error_with_work() {
        let mut ctx = anodizer_core::context::Context::test_fixture();
        let work = |_: &anodizer_core::context::Context| {
            let mut e = anodizer_core::PublishEvidence::new("x");
            e.primary_ref = Some("committed".into());
            Some(e)
        };

        let ok: anyhow::Result<u8> = keep_committed_on_failure(&mut ctx, Ok(1), work);
        assert_eq!(ok.unwrap(), 1);
        assert!(ctx.take_pending_evidence().is_none());

        let err: anyhow::Result<u8> =
            keep_committed_on_failure(&mut ctx, Err(anyhow::anyhow!("boom")), |_| None);
        assert!(err.is_err());
        assert!(ctx.take_pending_evidence().is_none());

        let err: anyhow::Result<u8> =
            keep_committed_on_failure(&mut ctx, Err(anyhow::anyhow!("boom")), work);
        assert_eq!(err.unwrap_err().to_string(), "boom");
        assert_eq!(
            ctx.take_pending_evidence().and_then(|e| e.primary_ref),
            Some("committed".to_string())
        );
    }

    #[test]
    fn rollback_empty_warning_msg_contains_publisher_and_target() {
        let ctx = anodizer_core::context::Context::test_fixture();
        let msg = rollback_empty_warning_msg(&ctx, "artifactory", "upload URLs");
        assert!(msg.contains("artifactory"));
        assert!(msg.contains("upload URLs"));
        assert!(msg.contains("verify"));
        assert!(msg.contains("manually"));
    }

    #[test]
    fn rollback_failure_warning_msg_https_names_env_var() {
        let msg = rollback_failure_warning_msg(
            "homebrew",
            "demo",
            "https://github.com/acme/homebrew-tap.git",
            &"auth denied",
            Some("HOMEBREW_TAP_TOKEN"),
        );
        assert!(
            msg.starts_with("homebrew revert+push failed for demo"),
            "{msg}"
        );
        assert!(
            msg.contains("https://github.com/acme/homebrew-tap.git"),
            "{msg}"
        );
        assert!(msg.contains("auth denied"), "{msg}");
        assert!(msg.contains("$HOMEBREW_TAP_TOKEN"), "{msg}");
        // The fallback ladder names EVERY var the resolution chain reads,
        // in precedence order (rendered from GITHUB_TOKEN_ENV_LADDER).
        assert!(
            msg.contains("ANODIZER_GITHUB_TOKEN or GITHUB_TOKEN or GH_TOKEN"),
            "{msg}"
        );
        assert!(msg.contains("manual cleanup"), "{msg}");
    }

    #[test]
    fn rollback_failure_warning_msg_ssh_points_at_private_key() {
        let msg = rollback_failure_warning_msg(
            "aur",
            "demo-bin",
            "ssh://aur@aur.archlinux.org/demo-bin.git",
            &"clone failed",
            None,
        );
        assert!(msg.contains("aur revert+push failed for demo-bin"), "{msg}");
        assert!(msg.contains("publish.aur.private_key"), "{msg}");
        assert!(msg.contains("GIT_SSH_COMMAND"), "{msg}");
        assert!(!msg.contains("ANODIZER_GITHUB_TOKEN"), "{msg}");
    }

    /// A configured private key with no custom `git_ssh_command` rides the
    /// default `ssh -i …` GIT_SSH_COMMAND, so the `ssh` binary itself must
    /// be demanded alongside `git` and the key material.
    #[test]
    fn aur_ssh_requirements_default_key_demands_ssh_tool() {
        let reqs = aur_ssh_requirements(Some("{{ .Env.AUR_SSH_KEY }}"), None);
        assert!(
            reqs.iter().any(|r| matches!(
                r,
                anodizer_core::EnvRequirement::Tool { name } if name == "ssh"
            )),
            "private key without git_ssh_command must demand ssh: {reqs:?}"
        );
        assert!(
            reqs.iter().any(|r| matches!(
                r,
                anodizer_core::EnvRequirement::KeyEnv { var, .. } if var == "AUR_SSH_KEY"
            )),
            "private key env ref must still be demanded as key material: {reqs:?}"
        );
    }

    /// A custom `git_ssh_command` replaces the default ssh invocation
    /// wholesale (git spawns the configured command instead), so `ssh`
    /// must not be demanded even when a private key is also set.
    #[test]
    fn aur_ssh_requirements_custom_ssh_command_lifts_ssh_tool() {
        let ssh_demanded = |reqs: &[anodizer_core::EnvRequirement]| {
            reqs.iter().any(|r| {
                matches!(
                    r,
                    anodizer_core::EnvRequirement::Tool { name } if name == "ssh"
                )
            })
        };
        let reqs = aur_ssh_requirements(
            Some("{{ .Env.AUR_SSH_KEY }}"),
            Some("ssh-wrapper -o IdentityAgent=none"),
        );
        assert!(
            !ssh_demanded(&reqs),
            "custom git_ssh_command must lift the ssh demand: {reqs:?}"
        );
        let reqs = aur_ssh_requirements(None, Some("{{ .Env.AUR_SSH_CMD }}"));
        assert!(
            !ssh_demanded(&reqs),
            "git_ssh_command without a key must not demand ssh: {reqs:?}"
        );
    }

    /// The preflight requirement for a repository token follows the publish
    /// chain on every forge. A GitHub run token satisfies it. A GitLab or
    /// Gitea run token does not, since it is never sent to GitHub, so the run
    /// needs the publisher variable or a GitHub variable. A templated
    /// `repository.token` that renders blank falls through on every forge, so
    /// the variables it reads join that list, and the publish resolves the
    /// publisher variable when only that one is set.
    #[test]
    fn the_repository_token_requirement_follows_the_publish_chain_on_every_forge() {
        use anodizer_core::config::RepositoryConfig;
        use anodizer_core::scm::ScmTokenType;
        use anodizer_core::test_helpers::TestContextBuilder;
        let ladder = ["ANODIZER_GITHUB_TOKEN", "GITHUB_TOKEN", "GH_TOKEN"];
        let any_of = |vars: &[&str]| anodizer_core::EnvRequirement::EnvAnyOf {
            vars: vars.iter().map(|v| v.to_string()).collect(),
        };
        let run = |token_type: ScmTokenType| {
            let mut ctx = TestContextBuilder::new()
                .sealed_env()
                .env("KREW_INDEX_TOKEN", "krew")
                .token(Some("run-token".into()))
                .build();
            ctx.token_type = token_type;
            ctx
        };
        let templated = RepositoryConfig {
            token: Some("{{ .Env.TAP_TOKEN }}".into()),
            ..Default::default()
        };

        let github = run(ScmTokenType::GitHub);
        assert_eq!(
            repo_token_requirement(&github, None, Some("KREW_INDEX_TOKEN")),
            None
        );

        for token_type in [ScmTokenType::GitLab, ScmTokenType::Gitea] {
            let ctx = run(token_type);
            let mut plain = vec!["KREW_INDEX_TOKEN"];
            plain.extend(ladder);
            assert_eq!(
                repo_token_requirement(&ctx, None, Some("KREW_INDEX_TOKEN")),
                Some(any_of(&plain)),
                "{token_type:?}"
            );
            let mut with_refs = vec!["TAP_TOKEN"];
            with_refs.extend(plain.iter().copied());
            assert_eq!(
                repo_token_requirement(&ctx, Some(&templated), Some("KREW_INDEX_TOKEN")),
                Some(any_of(&with_refs)),
                "{token_type:?}"
            );
            let mut ctx = ctx;
            ctx.template_vars_mut().set_env("TAP_TOKEN", "");
            assert_eq!(
                crate::util::resolve_repo_token(&ctx, Some(&templated), Some("KREW_INDEX_TOKEN"))
                    .unwrap()
                    .as_deref(),
                Some("krew"),
                "{token_type:?}"
            );
        }
    }

    /// A `repository.git.url` clone rides SSH: git spawns `ssh` (either the
    /// default transport or the `ssh -i …` GIT_SSH_COMMAND built for a
    /// configured key), so the `ssh` binary must be demanded alongside `git`
    /// — mirroring `aur_ssh_requirements`. Only a custom `ssh_command`
    /// (which replaces the invocation wholesale) lifts the demand.
    #[test]
    fn git_repo_requirements_ssh_url_demands_ssh_tool() {
        use anodizer_core::config::{GitRepoConfig, RepositoryConfig};
        use anodizer_core::test_helpers::TestContextBuilder;
        let ssh_demanded = |reqs: &[anodizer_core::EnvRequirement]| {
            reqs.iter().any(|r| {
                matches!(
                    r,
                    anodizer_core::EnvRequirement::Tool { name } if name == "ssh"
                )
            })
        };
        let repo_with_git = |ssh_command: Option<&str>| RepositoryConfig {
            git: Some(GitRepoConfig {
                url: Some("ssh://git@github.com/acme/tap.git".to_string()),
                ssh_command: ssh_command.map(str::to_string),
                private_key: Some("{{ .Env.TAP_SSH_KEY }}".to_string()),
            }),
            ..Default::default()
        };
        let ctx = TestContextBuilder::new().build();

        let reqs = git_repo_requirements(&ctx, Some(&repo_with_git(None)), None);
        assert!(
            ssh_demanded(&reqs),
            "an SSH git.url without a custom ssh_command must demand ssh: {reqs:?}"
        );

        let reqs = git_repo_requirements(
            &ctx,
            Some(&repo_with_git(Some("ssh-wrapper -o IdentityAgent=none"))),
            None,
        );
        assert!(
            !ssh_demanded(&reqs),
            "a custom ssh_command must lift the ssh demand: {reqs:?}"
        );

        let reqs = git_repo_requirements(&ctx, Some(&RepositoryConfig::default()), None);
        assert!(
            !ssh_demanded(&reqs),
            "the HTTPS clone path must not demand ssh: {reqs:?}"
        );
    }

    #[test]
    fn effective_publish_crates_returns_selected_verbatim_when_non_empty() {
        use anodizer_core::config::{CrateConfig, PublishConfig};
        use anodizer_core::test_helpers::TestContextBuilder;
        let ctx = TestContextBuilder::new()
            .crates(vec![
                CrateConfig {
                    name: "alpha".to_string(),
                    path: ".".to_string(),
                    tag_template: Some("v{{ .Version }}".to_string()),
                    publish: Some(PublishConfig::default()),
                    ..Default::default()
                },
                CrateConfig {
                    name: "beta".to_string(),
                    path: ".".to_string(),
                    tag_template: Some("v{{ .Version }}".to_string()),
                    publish: Some(PublishConfig::default()),
                    ..Default::default()
                },
            ])
            .selected_crates(vec!["beta".to_string()])
            .build();
        // The predicate returns true for both — but with a non-empty
        // selection, the helper MUST honor it verbatim and skip the
        // implicit-all branch entirely.
        let names = effective_publish_crates(&ctx, |_, _| true);
        assert_eq!(names, vec!["beta".to_string()]);
    }

    #[test]
    fn effective_publish_crates_implicit_all_scans_configured_crates() {
        use anodizer_core::config::{CrateConfig, PublishConfig};
        use anodizer_core::test_helpers::TestContextBuilder;
        let ctx = TestContextBuilder::new()
            .crates(vec![
                CrateConfig {
                    name: "alpha".to_string(),
                    path: ".".to_string(),
                    tag_template: Some("v{{ .Version }}".to_string()),
                    publish: Some(PublishConfig::default()),
                    ..Default::default()
                },
                CrateConfig {
                    name: "beta".to_string(),
                    path: ".".to_string(),
                    tag_template: Some("v{{ .Version }}".to_string()),
                    publish: Some(PublishConfig::default()),
                    ..Default::default()
                },
                CrateConfig {
                    name: "gamma".to_string(),
                    path: ".".to_string(),
                    tag_template: Some("v{{ .Version }}".to_string()),
                    publish: Some(PublishConfig::default()),
                    ..Default::default()
                },
            ])
            .build();
        // Predicate matches `alpha` and `gamma` only — `beta` is filtered
        // out so the implicit-all branch must skip it. Order matches the
        // config crate order.
        let names = effective_publish_crates(&ctx, |_, name| name == "alpha" || name == "gamma");
        assert_eq!(names, vec!["alpha".to_string(), "gamma".to_string()]);
    }

    #[test]
    fn effective_publish_crates_implicit_all_returns_empty_when_no_configured_crate() {
        use anodizer_core::test_helpers::TestContextBuilder;
        let ctx = TestContextBuilder::new().build();
        let names = effective_publish_crates(&ctx, |_, _| true);
        assert!(
            names.is_empty(),
            "no crates configured → empty vec, got {names:?}"
        );
    }

    #[test]
    fn is_top_level_block_configured_handles_none_some_empty_and_nonempty() {
        let none: Option<&Vec<u32>> = None;
        assert!(!is_top_level_block_configured(none));
        let empty: Vec<u32> = Vec::new();
        assert!(!is_top_level_block_configured(Some(&empty)));
        let one = vec![1u32];
        assert!(is_top_level_block_configured(Some(&one)));
    }

    /// `effective_publish_crates` must return workspace-only crates under
    /// implicit-all. A crate living exclusively in `workspaces[].crates` (not
    /// in `config.crates`) that carries a publisher block must be returned
    /// when no explicit `--crate` selection is present — matching the behavior
    /// of `--all` in the CLI dispatcher.
    #[test]
    fn effective_publish_crates_implicit_all_includes_workspace_only_crates() {
        use anodizer_core::config::{CrateConfig, PublishConfig, WorkspaceConfig};
        use anodizer_core::test_helpers::TestContextBuilder;

        // Top-level crates list is empty; the crate lives only in a workspace.
        let ws_crate = CrateConfig {
            name: "ws-only".to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            publish: Some(PublishConfig::default()),
            ..Default::default()
        };
        let ctx = TestContextBuilder::new()
            .crates(vec![])
            .workspaces(vec![WorkspaceConfig {
                name: "ws-a".to_string(),
                crates: vec![ws_crate],
                ..Default::default()
            }])
            .build();

        // Predicate always returns true (the publisher is configured for any name).
        let names = effective_publish_crates(&ctx, |_, _| true);
        assert_eq!(
            names,
            vec!["ws-only".to_string()],
            "workspace-only crate must appear under implicit-all"
        );
    }

    /// One test for the cross-publisher operator-line wording. Every
    /// per-crate publisher (krew, nix, homebrew, scoop, aur, chocolatey,
    /// winget, aur_source) formats its entry + no-config-block lines
    /// through these helpers, so this single test replaces the per-file
    /// copies that kept the `starting … publish — scanning` grep target
    /// aligned only by copy discipline.
    #[test]
    fn shared_operator_line_wording_is_stable() {
        assert_eq!(
            run_start_message("scoop", 3),
            "starting scoop publish — scanning 3 selected crates for a scoop config block"
        );
        // Vowel-initial publishers take "an" ("an aur", "an aur_source"),
        // matching aur's original hand-written entry line.
        assert_eq!(
            run_start_message("aur", 2),
            "starting aur publish — scanning 2 selected crates for an aur config block"
        );
        assert_eq!(
            no_config_block_message("krew", "demo"),
            "skipped krew for crate 'demo' — no krew config block"
        );
    }

    /// The name of the function a body from `function_bodies` declares.
    fn declared_fn_name(body: &str) -> Option<&str> {
        let at = body.find("fn ")? + 3;
        let rest = &body[at..];
        let end = rest.find(|c: char| !(c.is_alphanumeric() || c == '_'))?;
        Some(&rest[..end])
    }

    /// Each match of `opener` with the text of the brace block that opens
    /// right after it, braces included.
    fn blocks_after<'a>(text: &'a str, opener: &regex::Regex) -> Vec<(&'a str, &'a str)> {
        let mut blocks = Vec::new();
        for m in opener.find_iter(text) {
            let start = m.end() - 1;
            let mut depth = 0usize;
            for (i, c) in text[start..].char_indices() {
                match c {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            blocks.push((m.as_str(), &text[start..=start + i]));
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }
        blocks
    }

    /// The crate a source path belongs to: the text before `/src/`, or the
    /// whole path for a source outside a crate.
    fn crate_of(path: &str) -> &str {
        path.split_once("/src/").map_or(path, |(c, _)| c)
    }

    /// The function bodies a rollback body reaches, itself first, each with
    /// the index of its source. A call `name(`, `self.name(`, `Self::name(`
    /// or `path::name(` is followed into a function of that name in the
    /// same source; when the source has none, into the one function of that
    /// name in the same crate, then in the workspace; when several carry the
    /// name, into those whose path holds a segment the call is qualified
    /// with (`super::rollback::parallel_delete(` reaches
    /// `artifactory/rollback.rs`). A method called on a name whose type the
    /// body writes with `dyn`, with `impl` or with a generic parameter of its
    /// own signature that carries a bound (`y: &dyn Yank`,
    /// `Option<Box<dyn Yank>>`, `y: &T` under `T: Yank` or `where T: Yank`,
    /// `y: &impl Yank`) cannot be placed by its receiver, so `y.yank(`
    /// reaches every function named `yank` in the workspace. Calls are
    /// followed at any depth.
    fn rollback_path<'a>(
        sources: &'a [(&'a str, &'a [String])],
        index: &std::collections::HashMap<&'a str, Vec<(usize, usize)>>,
        root: (usize, usize),
    ) -> Vec<(usize, &'a str)> {
        use anodizer_core::test_helpers::test_sources::cached_regex;
        let call = cached_regex(r"(?:^|[^\w.]|self\.)((?:\w+::)*)(\w+)\s*\(");
        let typed_binding = cached_regex(r"\b([a-z_]\w*)\s*:\s*([^=;{,)]+?)\s*(?:[=;{,)]|$)");
        let generic_bound = cached_regex(r"(?:[<,]|\bwhere)\s*([A-Z]\w*)\s*:\s*\??[A-Za-z]");
        let word = cached_regex(r"\b\w+\b");
        let method_call = cached_regex(r"\b([a-z_]\w*)\s*\.\s*(\w+)\s*\(");
        let mut seen = std::collections::HashSet::from([root]);
        let mut queue = vec![root];
        let mut path = Vec::new();
        while let Some((s, b)) = queue.pop() {
            let (shown, bodies) = sources[s];
            let body = bodies[b].as_str();
            path.push((s, body));
            let inner = body.split_once('{').map_or("", |(_, rest)| rest);
            for c in call.captures_iter(inner) {
                let name = &c[2];
                let Some(all) = index.get(name) else {
                    continue;
                };
                let qualifiers: Vec<&str> = c[1]
                    .split("::")
                    .filter(|q| !q.is_empty() && !matches!(*q, "crate" | "super" | "self" | "Self"))
                    .collect();
                let same_file: Vec<_> = all.iter().filter(|(fs, _)| *fs == s).collect();
                let same_crate: Vec<_> = all
                    .iter()
                    .filter(|(fs, _)| crate_of(sources[*fs].0) == crate_of(shown))
                    .collect();
                let qualified = |set: &[&(usize, usize)]| -> Vec<(usize, usize)> {
                    set.iter()
                        .filter(|(fs, _)| {
                            qualifiers.iter().any(|q| {
                                sources[*fs].0.contains(&format!("/{q}/"))
                                    || sources[*fs].0.contains(&format!("/{q}.rs"))
                            })
                        })
                        .map(|t| **t)
                        .collect()
                };
                let reached: Vec<(usize, usize)> = if !same_file.is_empty() && qualifiers.is_empty()
                {
                    same_file.into_iter().copied().collect()
                } else if same_crate.len() == 1 {
                    vec![*same_crate[0]]
                } else if same_crate.len() > 1 {
                    qualified(&same_crate)
                } else if all.len() == 1 {
                    vec![all[0]]
                } else {
                    qualified(&all.iter().collect::<Vec<_>>())
                };
                for r in reached {
                    if seen.insert(r) {
                        queue.push(r);
                    }
                }
            }
            let signature = body.split_once('{').map_or(body, |(sig, _)| sig);
            let generics: std::collections::HashSet<&str> = generic_bound
                .captures_iter(signature)
                .filter_map(|c| c.get(1).map(|m| m.as_str()))
                .collect();
            let trait_objects: std::collections::HashSet<&str> = typed_binding
                .captures_iter(body)
                .filter(|c| {
                    word.find_iter(&c[2]).any(|w| {
                        matches!(w.as_str(), "dyn" | "impl") || generics.contains(w.as_str())
                    })
                })
                .filter_map(|c| c.get(1).map(|m| m.as_str()))
                .collect();
            for c in method_call.captures_iter(inner) {
                if !trait_objects.contains(&c[1]) {
                    continue;
                }
                for &r in index.get(&c[2]).into_iter().flatten() {
                    if seen.insert(r) {
                        queue.push(r);
                    }
                }
            }
        }
        path
    }

    /// The rollback paths that lose a target they left in place. A rollback
    /// path is a `fn rollback(` body, or any body that builds a
    /// `RollbackOutcome`, with every production function it reaches
    /// ([`rollback_path`]), in any source of the workspace. Each finding
    /// names the source and the function the shape sits in, and the
    /// rollback body it was reached from. A path is reported when:
    ///
    /// - it counts failures without turning the count into an error
    ///   (`RollbackOutcome`, or `if failed > 0 { bail!(…) }`);
    /// - a body that builds a `RollbackOutcome` does not return its
    ///   `.into_result()`: it drops it (`drop(outcome)`, `let _ = outcome`,
    ///   `let _result = outcome.into_result()`, a bare
    ///   `outcome.into_result();`) or never calls it;
    /// - an `Err(…)` arm, or another error branch (`if let Err(…) =`,
    ///   `if ….is_err()`, a failed status), returns `Ok(())`;
    /// - a failure branch (an `Err(…)`, `Failed(…)` or `Unproven(…)` arm, an
    ///   `if let Err(…) =` or `if ….is_err()` block, an `if !….is_success()`
    ///   or `if !….success()` block, an `else` block, a `let … else`) warns,
    ///   or moves to the next target, without recording the target
    ///   (`left_in_place`, `absence_unproven`, a `left`, failure, unresolved,
    ///   unrecorded or unproven list or count, a `Failed(…)` value) or
    ///   returning an error (`return Err`, `bail!`); a `return false` or any
    ///   other value handed back is no record, and a `true` tail is one only
    ///   for a caller that counts it as a failure;
    /// - an error branch (every failure branch but `else`) records its
    ///   target with `left_by_design` alone: a target a request failed on is
    ///   one a later run can remove;
    /// - an error is turned into a warning by `.map_err(|e| log.warn(…))`;
    /// - a `fn rollback(` warns inside a loop over its targets and builds no
    ///   `RollbackOutcome`, so a target it cannot undo reads as rolled back.
    fn rollback_paths_that_lose_a_target(sources: &[(&str, &[String])]) -> Vec<String> {
        use anodizer_core::test_helpers::test_sources::cached_regex;
        let counter =
            cached_regex(r"\b\w*fail\w*\s*\+=|let\s+mut\s+\w*fail\w*\s*(?::\s*usize\s*)?=\s*0\b");
        let count_to_error = cached_regex(r"if\s+\w*fail\w*\s*>\s*0\s*\{\s*(?:anyhow::)?bail!");
        let err_arm = cached_regex(r"Err\([^)]*\)\)*\s*=>\s*\{");
        let failure_branch = cached_regex(
            r"(?:\bErr\([^)]*\)|\bFailed\([^)]*\)|\bUnproven\([^)]*\))\)*\s*=>\s*\{|if\s+!\s*[\w.()]*\.(?:is_)?success\(\)\s*\{|if\s+let\s+(?:\w+\()*Err\([^)]*\)\)*\s*=[^{;]*\{|\bif\s+[^{;]*\.is_err\(\)\s*\{|\belse\s*\{",
        );
        let error_branch = cached_regex(
            r"(?:\bErr\([^)]*\)|\bFailed\([^)]*\)|\bUnproven\([^)]*\))\)*\s*=>\s*\{|if\s+!\s*[\w.()]*\.(?:is_)?success\(\)\s*\{|if\s+let\s+(?:\w+\()*Err\([^)]*\)\)*\s*=[^{;]*\{|\bif\s+[^{;]*\.is_err\(\)\s*\{",
        );
        let bare_warn_arm =
            cached_regex(r"(?:\bErr\([^)]*\)|\bFailed\([^)]*\))\)*\s*=>\s*log\.warn\(");
        let records = cached_regex(
            r"\bleft_in_place\(|\babsence_unproven\(|\bleft(?:_\w+)?(?:\s*\.push)?\(|\bleft\w*\s*\.extend(?:_from_slice)?\(|\w*fail\w*\s*\+=|\w*(?:fail|unresolved|unrecorded|unproven)\w*\s*\.push\(|\.\d+\s*\.push\(|\.\d+\s*\+=|return\s+Err\(|bail!|\bErr\(|\bFailed\(|(?m)^\s*true\s*$",
        );
        let by_design_only = |block: &str| {
            block.contains("left_by_design(")
                && !block.contains("left_in_place(")
                && !block.contains("return Err(")
                && !block.contains("bail!")
        };
        let warning_for_error = cached_regex(r"map_err\(\s*\|[^|]*\|\s*\{?\s*log\.warn\(");
        let outcome_dropped = cached_regex(
            r"drop\(\s*\w*outcome\b|let\s+_\w*\s*=\s*\w*outcome\b|(?m)^\s*\w*outcome\s*\.into_result\(\)\s*;",
        );
        let for_loop = cached_regex(r"\bfor\s+[^{;]*\{");
        let builds_outcome = |b: &str| b.contains("RollbackOutcome::new(");
        let mut index: std::collections::HashMap<&str, Vec<(usize, usize)>> =
            std::collections::HashMap::new();
        for (s, (_, bodies)) in sources.iter().enumerate() {
            for (b, body) in bodies.iter().enumerate() {
                if let Some(name) = declared_fn_name(body)
                    && name != "rollback"
                {
                    index.entry(name).or_default().push((s, b));
                }
            }
        }
        let mut findings = Vec::new();
        for (s, (root_shown, bodies)) in sources.iter().enumerate() {
            for (b, body) in bodies.iter().enumerate() {
                let Some((header, _)) = body.split_once('{') else {
                    continue;
                };
                if header.contains(';') {
                    continue;
                }
                let is_rollback = header.trim_start().starts_with("fn rollback(");
                if !is_rollback && !builds_outcome(body) {
                    continue;
                }
                let root_name = declared_fn_name(body).unwrap_or("?");
                let path = rollback_path(sources, &index, (s, b));
                let joined = path.iter().map(|(_, t)| *t).collect::<Vec<_>>().join("\n");
                let at = |ps: usize, text: &str| {
                    let name = declared_fn_name(text).unwrap_or("?");
                    if ps == s && name == root_name {
                        format!("{}: `{name}`", sources[ps].0)
                    } else {
                        format!(
                            "{}: `{name}` (reached from `{root_name}` in {root_shown})",
                            sources[ps].0
                        )
                    }
                };
                if counter.is_match(&joined)
                    && !joined.contains("RollbackOutcome")
                    && !count_to_error.is_match(&joined)
                {
                    findings.push(format!(
                        "{}: counts rollback failures without returning them as an error",
                        at(s, body)
                    ));
                }
                for &(ps, text) in &path {
                    let here = at(ps, text);
                    if builds_outcome(text)
                        && (!text.contains(".into_result()") || outcome_dropped.is_match(text))
                    {
                        findings.push(format!(
                            "{here}: builds a RollbackOutcome and does not return its `.into_result()`"
                        ));
                    }
                    for (_, block) in blocks_after(text, err_arm) {
                        if block.contains("return Ok(())") {
                            findings.push(format!(
                                "{here}: an `Err` arm returns `Ok(())`: {}",
                                block.lines().next().unwrap_or_default().trim()
                            ));
                        }
                    }
                    for (opener, block) in blocks_after(text, failure_branch) {
                        if block.contains("return Ok(())") {
                            continue;
                        }
                        let moves_on = block.contains("continue;") || block.contains("log.warn(");
                        let line = || {
                            block
                                .lines()
                                .find(|l| {
                                    l.contains("warn")
                                        || l.contains("continue")
                                        || l.contains("left_by_design")
                                })
                                .unwrap_or_default()
                                .trim()
                                .to_string()
                        };
                        if moves_on && !by_design_only(block) && !records.is_match(block) {
                            findings.push(format!(
                                "{here}: a failure branch (`{}`) moves on without recording the target: {}",
                                opener.split_whitespace().collect::<Vec<_>>().join(" "),
                                line()
                            ));
                        }
                    }
                    for (opener, block) in blocks_after(text, error_branch) {
                        if !err_arm.is_match(opener) && block.contains("return Ok(())") {
                            findings.push(format!(
                                "{here}: a failure branch (`{}`) returns `Ok(())`",
                                opener.split_whitespace().collect::<Vec<_>>().join(" "),
                            ));
                        }
                        if by_design_only(block) {
                            findings.push(format!(
                                "{here}: a failure branch (`{}`) records its target as left by design: {}",
                                opener.split_whitespace().collect::<Vec<_>>().join(" "),
                                block
                                    .lines()
                                    .find(|l| l.contains("left_by_design"))
                                    .unwrap_or_default()
                                    .trim()
                            ));
                        }
                    }
                    for m in warning_for_error.find_iter(text) {
                        findings.push(format!(
                            "{here}: an error is turned into a warning: {}",
                            m.as_str().trim()
                        ));
                    }
                    for m in bare_warn_arm.find_iter(text) {
                        let mut depth = 0usize;
                        let close = text[m.end() - 1..]
                            .char_indices()
                            .find(|&(_, c)| {
                                match c {
                                    '(' => depth += 1,
                                    ')' => depth -= 1,
                                    _ => {}
                                }
                                depth == 0
                            })
                            .map_or(text.len(), |(i, _)| m.end() + i);
                        findings.push(format!(
                            "{here}: a failure arm only warns: {}",
                            text[m.start()..close]
                                .split_whitespace()
                                .collect::<Vec<_>>()
                                .join(" ")
                        ));
                    }
                }
                if is_rollback
                    && !joined.contains("RollbackOutcome")
                    && blocks_after(&joined, for_loop)
                        .iter()
                        .any(|(_, b)| b.contains("log.warn("))
                {
                    findings.push(format!(
                        "{}: warns per target without recording it in a RollbackOutcome \
                         (`left_by_design` for a target no rollback can undo)",
                        at(s, body)
                    ));
                }
            }
        }
        // Two sites of one shape in one body print the same text; each is
        // numbered so an exemption names one of them.
        let mut sites: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for f in &findings {
            *sites.entry(f.clone()).or_default() += 1;
        }
        let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        let mut findings: Vec<String> = findings
            .into_iter()
            .map(|f| match sites[&f] {
                1 => f,
                n => {
                    let k = seen.entry(f.clone()).or_default();
                    *k += 1;
                    format!("{f} (site {k} of {n})")
                }
            })
            .collect();
        findings.sort();
        findings
    }

    /// The site a rollback finding reports for function `name` of `file`:
    /// the text past the place it names (`…<file>: `<name>`` and any
    /// `(reached from …)`), the shape with the call or line it found,
    /// `a failure arm only warns: Err(_) => log.warn(&format!("…"))`, and a
    /// `(site N of M)` when the body holds the same text more than once. One
    /// site reached from several rollbacks reads the same.
    fn finding_shape<'f>(finding: &'f str, file: &str, name: &str) -> Option<&'f str> {
        let place = format!("{file}: `{name}`");
        let rest = &finding[finding.find(&place)? + place.len()..];
        let rest = match rest.strip_prefix(" (reached from ") {
            Some(reached) => &reached[reached.find(')')? + 1..],
            None => rest,
        };
        rest.strip_prefix(": ")
    }

    #[test]
    fn every_rollback_that_leaves_a_target_in_place_returns_an_error() {
        use anodizer_core::test_helpers::test_sources::production_corpus;
        let corpus = production_corpus();
        let shown: Vec<String> = corpus
            .iter()
            .map(|s| s.path.to_string_lossy().replace('\\', "/"))
            .collect();
        let sources: Vec<(&str, &[String])> = corpus
            .iter()
            .zip(&shown)
            .map(|(s, p)| (p.as_str(), s.bodies.as_slice()))
            .collect();
        let rollbacks = sources
            .iter()
            .flat_map(|(_, b)| b.iter())
            .filter(|b| b.trim_start().starts_with("fn rollback("))
            .count();
        // Functions a rollback reaches that hold no target: their failure
        // branches are about something else. Each entry exempts one kind of
        // finding in one function, and must still be reported by the scan,
        // so an entry that no longer matches fails.
        // Each entry names one site: the function, the finding's text past
        // the place, and the reason that site holds no target.
        const NOT_A_ROLLBACK_STEP: &[(&str, &str, &str, &str)] = &[
            (
                "crates/core/src/env_expand.rs",
                "expand_with",
                "a failure branch (`else {`) moves on without recording the target: continue;",
                "expands `${VAR}` in a recorded template; its `continue` steps past a character",
            ),
            (
                "crates/core/src/git/tags/family.rs",
                "excluded_sibling_prefixes",
                "a failure branch (`else {`) moves on without recording the target: continue;",
                "lists the tag prefixes of sibling families; its `continue` skips a template with no prefix",
            ),
            (
                "crates/core/src/git/tree_guard.rs",
                "read_index",
                "a failure branch (`else {`) moves on without recording the target: continue;",
                "reads the checkout's index for a version writeback's put-back; its `continue` skips an `ls-files -s` record with no tab",
            ),
            (
                "crates/core/src/parallel.rs",
                "lock_recover",
                "a failure branch (`Err(poisoned) => {`) moves on without recording the target: log.warn(&format!(",
                "recovers a mutex a panicked worker poisoned and returns its state, the targets recorded so far included",
            ),
            (
                "crates/core/src/run/exec.rs",
                "capture_inner",
                "a failure arm only warns: Err(_) => log.warn(&format!(\"{label}: timeout watchdog thread panicked\"))",
                "the timeout watchdog thread panicked; the command's own result goes back to the caller",
            ),
            (
                "crates/stage-publish/src/aur/publisher.rs",
                "resolve_aur_credentials_from_config",
                "a failure branch (`else {`) moves on without recording the target: continue;",
                "looks for the AUR key among the crates; its `continue` skips a crate with no aur block",
            ),
            (
                "crates/stage-publish/src/cargo/oidc.rs",
                "revoke_trusted_publishing_token",
                "a failure arm only warns: Err(e) => log.warn(&format!( \"cargo: best-effort revoke of the Trusted Publishing token failed ({}); it \\ self-expires in ~30 minutes\", redact_bearer_tokens(&format!(\"{e:#}\")) ))",
                "revokes the short-lived crates.io token, which expires on its own; no published version is involved",
            ),
        ];
        let mut unused: Vec<&(&str, &str, &str, &str)> = NOT_A_ROLLBACK_STEP.iter().collect();
        let findings: Vec<String> = rollback_paths_that_lose_a_target(&sources)
            .into_iter()
            .filter(|f| {
                let listed = NOT_A_ROLLBACK_STEP
                    .iter()
                    .find(|(file, name, site, _)| finding_shape(f, file, name) == Some(*site));
                if let Some(entry) = listed {
                    unused.retain(|u| (u.0, u.1, u.2) != (entry.0, entry.1, entry.2));
                }
                listed.is_none()
            })
            .collect();
        assert!(
            unused.is_empty(),
            "NOT_A_ROLLBACK_STEP entries the scan no longer reports: {unused:?}\n\
             the sites it reports:\n{}",
            findings.join("\n")
        );
        assert!(
            rollbacks >= 20,
            "the scan found only {rollbacks} rollback bodies; it no longer reads the publishers"
        );
        assert!(
            findings.is_empty(),
            "a rollback that leaves a target in place must return the error \
             `anodizer_core::RollbackOutcome` builds, so the row is RollbackFailed \
             and `tag rollback` keeps the tags:\n{}",
            findings.join("\n")
        );
    }

    #[test]
    fn the_rollback_scan_reports_a_lost_target_in_every_spelling() {
        let scan_files = |files: &[(&str, &str)]| {
            let bodies: Vec<Vec<String>> = files
                .iter()
                .map(|(_, src)| anodizer_core::test_helpers::test_sources::function_bodies(src))
                .collect();
            let sources: Vec<(&str, &[String])> = files
                .iter()
                .zip(&bodies)
                .map(|((path, _), b)| (*path, b.as_slice()))
                .collect();
            rollback_paths_that_lose_a_target(&sources)
        };
        let scan = |src: &str| scan_files(&[("crates/p/src/f.rs", src)]);
        let reported = [
            "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut failed = 0usize;\n        for t in ts { if del(t).is_err() { failed += 1; } }\n        log.status(&format!(\"{failed} failed\"));\n        Ok(())\n    }\n",
            "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        delete_all(ctx)\n    }\n    fn delete_all(ctx: &Context) -> Result<()> {\n        let mut failures = 0;\n        failures += 1;\n        Ok(())\n    }\n",
            "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let token = match token(ctx) {\n            Err(e) => {\n                log.warn(\"no token\");\n                return Ok(());\n            }\n            Ok(t) => t,\n        };\n        Ok(())\n    }\n",
            "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut outcome = RollbackOutcome::new(\"x\");\n        for t in ts {\n            let r = match query(t) {\n                Err(e) => {\n                    log.warn(\"query failed\");\n                    continue;\n                }\n                Ok(r) => r,\n            };\n        }\n        outcome.into_result()\n    }\n",
            // A `Failed(…)` arm that warns and records nothing.
            "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut outcome = RollbackOutcome::new(\"x\");\n        for t in ts {\n            match delete(t) {\n                DeleteOutcome::Deleted => {}\n                DeleteOutcome::Failed(why) => {\n                    log.warn(&format!(\"DELETE {} failed: {why}\", t.url));\n                }\n            }\n        }\n        outcome.into_result()\n    }\n",
            // An outcome dropped and success returned.
            "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut outcome = RollbackOutcome::new(\"x\");\n        for t in ts {\n            if unpublish(t).is_err() {\n                outcome.left_in_place(t.name.clone());\n            }\n        }\n        drop(outcome);\n        Ok(())\n    }\n",
            // An `Err(…)` arm that warns without `continue` and records nothing.
            "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut outcome = RollbackOutcome::new(\"x\");\n        for t in ts {\n            match mark_deleted(t) {\n                Ok(()) => {}\n                Err(e) => {\n                    log.warn(&format!(\"failed to mark {}: {e:#}\", t.name));\n                }\n            }\n        }\n        outcome.into_result()\n    }\n",
            // A refused status that only warns.
            "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut outcome = RollbackOutcome::new(\"x\");\n        for t in ts {\n            let resp = send(t)?;\n            if !resp.status().is_success() {\n                log.warn(&format!(\"DELETE {} refused\", t.url));\n            }\n        }\n        outcome.into_result()\n    }\n",
            // A single-expression arm that only warns.
            "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut outcome = RollbackOutcome::new(\"x\");\n        for t in ts {\n            match close(t) {\n                Ok(()) => {}\n                Err(e) => log.warn(&format!(\"close {} failed: {e:#}\", t.name)),\n            }\n        }\n        outcome.into_result()\n    }\n",
            // A warn-only rollback over its targets.
            "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        for t in ts {\n            log.warn(&format!(\"cannot undo {}; remove it by hand\", t.name));\n        }\n        Ok(())\n    }\n",
            // A helper that builds the outcome and drops it.
            "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        crate::util::revert_all(ctx)\n    }\n    fn sweep(ts: &[T]) -> Result<()> {\n        let mut outcome = RollbackOutcome::new(\"x\");\n        outcome.left_in_place(\"a\");\n        let _ = outcome;\n        Ok(())\n    }\n",
            // A failure arm whose `Err` sits inside another pattern, in each arm form.
            "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut outcome = RollbackOutcome::new(\"x\");\n        for h in hs {\n            match h.join() {\n                Ok(Ok(())) => {}\n                Ok(Err(e)) => log.warn(&format!(\"delete failed: {e:#}\")),\n                Err(_) => outcome.left_in_place(\"a\"),\n            }\n        }\n        outcome.into_result()\n    }\n",
            "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut outcome = RollbackOutcome::new(\"x\");\n        for t in ts {\n            match next(t) {\n                Some(Err(e)) => {\n                    log.warn(&format!(\"delete failed: {e:#}\"));\n                }\n                _ => {}\n            }\n        }\n        outcome.into_result()\n    }\n",
            "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut outcome = RollbackOutcome::new(\"x\");\n        for h in hs {\n            if let Ok(Err(e)) = h.join() {\n                log.warn(&format!(\"delete failed: {e:#}\"));\n            }\n        }\n        outcome.into_result()\n    }\n",
        ];
        for src in reported {
            assert_eq!(scan(src).len(), 1, "{src}");
        }
        // Each shape names the source, the function it sits in and the shape.
        let cargo_like = |branch: &str| {
            format!(
                "    fn rollback(&self, ctx: &Context) -> Result<()> {{\n        let mut outcome = RollbackOutcome::new(\"cargo\");\n        for t in ts {{\n{branch}        }}\n        outcome.into_result()\n    }}\n"
            )
        };
        let shapes = [
            (
                cargo_like(
                    "            if yanked(t) {\n                log.status(\"yanked\");\n            } else {\n                log.warn(&format!(\"cargo yank of {} failed\", t.name));\n            }\n",
                ),
                "crates/p/src/f.rs: `rollback`: a failure branch (`else {`) moves on without recording the target",
            ),
            (
                "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut outcome = RollbackOutcome::new(\"cargo\");\n        for t in ts {\n            if yank(t).is_err() {\n                outcome.left_in_place(t.name.clone());\n            }\n        }\n        let _result = outcome.into_result();\n        Ok(())\n    }\n".to_string(),
                "crates/p/src/f.rs: `rollback`: builds a RollbackOutcome and does not return its `.into_result()`",
            ),
            (
                "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut outcome = RollbackOutcome::new(\"cargo\");\n        for t in ts {\n            if yank(t).is_err() {\n                outcome.left_in_place(t.name.clone());\n            }\n        }\n        outcome.into_result();\n        Ok(())\n    }\n".to_string(),
                "crates/p/src/f.rs: `rollback`: builds a RollbackOutcome and does not return its `.into_result()`",
            ),
            (
                cargo_like(
                    "            let Ok(output) = command.recorded_output().map_err(|e| {\n                log.warn(&format!(\"cargo yank could not run: {e:#}\"))\n            }) else {\n                continue;\n            };\n",
                ),
                "crates/p/src/f.rs: `rollback`: an error is turned into a warning",
            ),
            (
                cargo_like(
                    "            let output = match command.recorded_output() {\n                Ok(output) => output,\n                Err(e) => {\n                    log.warn(&format!(\"cargo yank could not run: {e:#}\"));\n                    outcome.left_by_design(t.name.clone());\n                    continue;\n                }\n            };\n",
                ),
                "crates/p/src/f.rs: `rollback`: a failure branch (`Err(e) => {`) records its target as left by design",
            ),
            (
                cargo_like(
                    "            let output = command.recorded_output();\n            if let Err(e) = &output {\n                log.warn(&format!(\"cargo yank could not run: {e:#}\"));\n                continue;\n            }\n",
                ),
                "crates/p/src/f.rs: `rollback`: a failure branch (`if let Err(e) = &output {`) moves on without recording the target",
            ),
            (
                cargo_like(
                    "            if command.recorded_output().is_err() {\n                log.warn(\"cargo yank could not run\");\n                continue;\n            }\n",
                ),
                "crates/p/src/f.rs: `rollback`: a failure branch (`if command.recorded_output().is_err() {`) moves on without recording the target",
            ),
            (
                cargo_like(
                    "            let output = command.recorded_output()?;\n            if !output.status.success() {\n                log.warn(\"cargo yank refused\");\n            }\n",
                ),
                "crates/p/src/f.rs: `rollback`: a failure branch (`if !output.status.success() {`) moves on without recording the target",
            ),
        ];
        let shapes = {
            let mut shapes = shapes.to_vec();
            shapes.push((
                cargo_like(
                    "            if let Err(e) = command.recorded_output() {\n                log.warn(&format!(\"cargo yank could not run: {e:#}\"));\n                return Ok(());\n            }\n",
                ),
                "crates/p/src/f.rs: `rollback`: a failure branch (`if let Err(e) = command.recorded_output() {`) returns `Ok(())`",
            ));
            // A `false` handed back is no record of the target.
            shapes.push((
                "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut outcome = RollbackOutcome::new(\"x\");\n        for t in ts {\n            yank_one(t);\n        }\n        outcome.into_result()\n    }\n    fn yank_one(t: &T) -> bool {\n        if let Err(e) = run(t) {\n            log.warn(\"x\");\n            return false;\n        }\n        true\n    }\n".to_string(),
                "crates/p/src/f.rs: `yank_one` (reached from `rollback` in crates/p/src/f.rs): a failure branch (`if let Err(e) = run(t) {`) moves on without recording the target",
            ));
            // A method called through a trait object reaches every function
            // of that name.
            shapes.push((
                "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut outcome = RollbackOutcome::new(\"cargo\");\n        for t in ts {\n            let y: &dyn Yank = &QuietYank;\n            y.yank(&mut command, &log);\n        }\n        outcome.into_result()\n    }\n}\ntrait Yank {\n    fn yank(&self, command: &mut Command, log: &StageLogger);\n}\nimpl Yank for QuietYank {\n    fn yank(&self, command: &mut Command, log: &StageLogger) {\n        if let Err(e) = command.recorded_output() {\n            log.warn(&format!(\"cargo yank could not run: {e:#}\"));\n        }\n    }\n".to_string(),
                "crates/p/src/f.rs: `yank` (reached from `rollback` in crates/p/src/f.rs): a failure branch (`if let Err(e) = command.recorded_output() {`) moves on without recording the target",
            ));
            // The same call through a generic bound, a `where` clause, an
            // `impl Trait` parameter and a wrapped trait object.
            shapes.push((
                "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut outcome = RollbackOutcome::new(\"cargo\");\n        for t in ts {\n            quiet_yank(&QuietYank, &mut command, &log);\n        }\n        outcome.into_result()\n    }\n    fn quiet_yank<T: Yank>(y: &T, command: &mut Command, log: &StageLogger) {\n        y.yank(command, log);\n    }\n}\ntrait Yank {\n    fn yank(&self, command: &mut Command, log: &StageLogger);\n}\nimpl Yank for QuietYank {\n    fn yank(&self, command: &mut Command, log: &StageLogger) {\n        if let Err(e) = command.recorded_output() {\n            log.warn(&format!(\"cargo yank could not run: {e:#}\"));\n        }\n    }\n".to_string(),
                "crates/p/src/f.rs: `yank` (reached from `rollback` in crates/p/src/f.rs): a failure branch (`if let Err(e) = command.recorded_output() {`) moves on without recording the target",
            ));
            shapes.push((
                "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut outcome = RollbackOutcome::new(\"cargo\");\n        for t in ts {\n            quiet_yank(&QuietYank, &mut command, &log);\n        }\n        outcome.into_result()\n    }\n    fn quiet_yank<T>(y: &T, command: &mut Command, log: &StageLogger)\n    where\n        T: Yank,\n    {\n        y.yank(command, log);\n    }\n}\ntrait Yank {\n    fn yank(&self, command: &mut Command, log: &StageLogger);\n}\nimpl Yank for QuietYank {\n    fn yank(&self, command: &mut Command, log: &StageLogger) {\n        if let Err(e) = command.recorded_output() {\n            log.warn(&format!(\"cargo yank could not run: {e:#}\"));\n        }\n    }\n".to_string(),
                "crates/p/src/f.rs: `yank` (reached from `rollback` in crates/p/src/f.rs): a failure branch (`if let Err(e) = command.recorded_output() {`) moves on without recording the target",
            ));
            shapes.push((
                "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut outcome = RollbackOutcome::new(\"cargo\");\n        for t in ts {\n            quiet_yank(&QuietYank, &mut command, &log);\n        }\n        outcome.into_result()\n    }\n    fn quiet_yank(y: &impl Yank, command: &mut Command, log: &StageLogger) {\n        y.yank(command, log);\n    }\n}\ntrait Yank {\n    fn yank(&self, command: &mut Command, log: &StageLogger);\n}\nimpl Yank for QuietYank {\n    fn yank(&self, command: &mut Command, log: &StageLogger) {\n        if let Err(e) = command.recorded_output() {\n            log.warn(&format!(\"cargo yank could not run: {e:#}\"));\n        }\n    }\n".to_string(),
                "crates/p/src/f.rs: `yank` (reached from `rollback` in crates/p/src/f.rs): a failure branch (`if let Err(e) = command.recorded_output() {`) moves on without recording the target",
            ));
            shapes.push((
                "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut outcome = RollbackOutcome::new(\"cargo\");\n        for t in ts {\n            let y: Option<Box<dyn Yank>> = Some(Box::new(QuietYank));\n            if let Some(y) = &y {\n                y.yank(&mut command, &log);\n            }\n        }\n        outcome.into_result()\n    }\n}\ntrait Yank {\n    fn yank(&self, command: &mut Command, log: &StageLogger);\n}\nimpl Yank for QuietYank {\n    fn yank(&self, command: &mut Command, log: &StageLogger) {\n        if let Err(e) = command.recorded_output() {\n            log.warn(&format!(\"cargo yank could not run: {e:#}\"));\n        }\n    }\n".to_string(),
                "crates/p/src/f.rs: `yank` (reached from `rollback` in crates/p/src/f.rs): a failure branch (`if let Err(e) = command.recorded_output() {`) moves on without recording the target",
            ));
            shapes
        };
        for (src, shape) in &shapes {
            let found = scan(src);
            assert!(
                found.iter().any(|f| f.starts_with(shape)),
                "{src}\nwant {shape}\ngot {found:?}"
            );
        }
        // A helper in another source, reached through a qualified call, in
        // the same crate and in another crate.
        let publisher = "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut outcome = RollbackOutcome::new(\"artifactory\");\n        let (_, _, failed) = super::rollback::parallel_delete(&client, &jobs, &log);\n        for f in failed {\n            outcome.left_in_place(f);\n        }\n        outcome.into_result()\n    }\n";
        let lossy_helper = "pub(crate) fn parallel_delete(client: &Client, jobs: &[Job], log: &StageLogger) -> (usize, usize, Vec<String>) {\n    let counts = Mutex::new((0usize, 0usize, Vec::<String>::new()));\n    fan_out(jobs, |job| match delete_one(client, job) {\n        DeleteOutcome::Deleted => {}\n        DeleteOutcome::Failed(why) => {\n            log.warn(&format!(\"DELETE {why}\"));\n        }\n    });\n    take(counts)\n}\n";
        let recording_helper = "pub(crate) fn parallel_delete(client: &Client, jobs: &[Job], log: &StageLogger) -> (usize, usize, Vec<String>) {\n    let counts = Mutex::new((0usize, 0usize, Vec::<String>::new()));\n    fan_out(jobs, |job| match delete_one(client, job) {\n        DeleteOutcome::Deleted => {}\n        DeleteOutcome::Failed(why) => {\n            log.warn(&format!(\"DELETE {why}\"));\n            lock_recover(&counts, log, \"artifactory\")\n                .2\n                .push(job.url.clone());\n        }\n    });\n    take(counts)\n}\n";
        let found = scan_files(&[
            ("crates/p/src/artifactory/publisher.rs", publisher),
            ("crates/p/src/artifactory/rollback.rs", lossy_helper),
            ("crates/p/src/uploads.rs", recording_helper),
        ]);
        assert_eq!(
            found,
            [
                "crates/p/src/artifactory/rollback.rs: `parallel_delete` (reached from `rollback` in crates/p/src/artifactory/publisher.rs): a failure branch (`Failed(why) => {`) moves on without recording the target: log.warn(&format!(\"DELETE {why}\"));"
            ],
        );
        let found = scan_files(&[
            ("crates/p/src/artifactory/publisher.rs", publisher),
            ("crates/q/src/util/fan.rs", lossy_helper),
        ]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].starts_with(
                "crates/q/src/util/fan.rs: `parallel_delete` (reached from `rollback`"
            ),
            "{found:?}"
        );
        assert!(
            scan_files(&[
                ("crates/p/src/artifactory/publisher.rs", publisher),
                ("crates/p/src/artifactory/rollback.rs", recording_helper),
            ])
            .is_empty()
        );
        let clean = [
            "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut outcome = RollbackOutcome::new(\"x\");\n        for t in ts {\n            match del(t) {\n                Err(e) => {\n                    log.warn(\"x\");\n                    outcome.left_in_place(t.name.clone());\n                    continue;\n                }\n                Ok(()) => {}\n            }\n        }\n        outcome.into_result()\n    }\n",
            "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut failed = 0usize;\n        failed += 1;\n        if failed > 0 {\n            anyhow::bail!(\"{failed} failed\");\n        }\n        Ok(())\n    }\n",
            "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        log.warn(\"warn-only: remove it by hand\");\n        Ok(())\n    }\n",
            // Each failure spelling recorded, and the outcome returned.
            "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut outcome = RollbackOutcome::new(\"x\");\n        for t in ts {\n            match delete(t) {\n                DeleteOutcome::Deleted => {}\n                DeleteOutcome::Failed(why) => {\n                    log.warn(&format!(\"DELETE {} failed: {why}\", t.url));\n                    outcome.left_in_place(t.url.clone());\n                }\n            }\n            match mark_deleted(t) {\n                Ok(()) => {}\n                Err(e) => {\n                    log.warn(&format!(\"failed to mark {}: {e:#}\", t.name));\n                    outcome.left_in_place(t.name.clone());\n                }\n            }\n            let resp = send(t)?;\n            if !resp.status().is_success() {\n                log.warn(&format!(\"DELETE {} refused\", t.url));\n                outcome.left_in_place(t.url.clone());\n            }\n        }\n        outcome.into_result()\n    }\n",
            // A warn-only rollback that records each target by design.
            "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut outcome = RollbackOutcome::new(\"x\");\n        for t in ts {\n            outcome.left_by_design(t.name.clone());\n            log.warn(&format!(\"cannot undo {}; remove it by hand\", t.name));\n        }\n        outcome.into_result()\n    }\n",
            // A tally field pushed on a line of its own, as rustfmt splits a long chain.
            "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut outcome = RollbackOutcome::new(\"k\");\n        for t in ts {\n            if close(t).is_err() {\n                log.warn(\"x\");\n                lock_recover(&counts, &log, \"k\")\n                    .2\n                    .push(t.url.clone());\n            }\n        }\n        tally(&mut outcome, counts);\n        outcome.into_result()\n    }\n",
            // A target no request can remove, recorded by design outside any failure branch.
            "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut outcome = RollbackOutcome::new(\"npm\");\n        for t in ts {\n            match unpublish(t) {\n                Ok(Unpublish::Done) => {}\n                Ok(Unpublish::TooLate) => {\n                    log.warn(\"past the window\");\n                    outcome.left_by_design(t.name.clone());\n                }\n                Err(e) => {\n                    log.warn(\"x\");\n                    outcome.left_in_place(t.name.clone());\n                }\n            }\n        }\n        outcome.into_result()\n    }\n",
            // An `else` branch and a `let … else` that record the target.
            "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut outcome = RollbackOutcome::new(\"x\");\n        for t in ts {\n            let Some(sha) = t.commit.as_deref() else {\n                log.warn(\"no commit recorded\");\n                outcome.left_in_place(t.repo.clone());\n                continue;\n            };\n            if revert(sha) {\n                log.status(\"reverted\");\n            } else {\n                log.warn(\"revert failed\");\n                outcome.left_in_place(t.repo.clone());\n            }\n        }\n        outcome.into_result()\n    }\n",
            // An `Err` arm that propagates.
            "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut outcome = RollbackOutcome::new(\"x\");\n        let r = match query() {\n            Ok(r) => r,\n            Err(e) => {\n                log.warn(\"query failed\");\n                return Err(e);\n            }\n        };\n        outcome.into_result()\n    }\n",
        ];
        for src in clean {
            assert!(scan(src).is_empty(), "{src}: {:?}", scan(src));
        }
        // A method on a receiver the body did not bind to a trait object is
        // not followed by name.
        assert!(
            scan("    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut outcome = RollbackOutcome::new(\"cargo\");\n        q.yank(&mut command, &log);\n        outcome.into_result()\n    }\n    fn yank(&self, command: &mut Command, log: &StageLogger) {\n        if let Err(e) = command.recorded_output() {\n            log.warn(\"x\");\n        }\n    }\n").is_empty()
        );
        // An exemption names one site: the function and the finding's text.
        let finding = "/w/crates/core/src/run/exec.rs: `capture_inner` (reached from `rollback` in /w/crates/p/src/aur/publisher.rs): a failure arm only warns: Err(_) => log.warn(\"x\")";
        assert_eq!(
            finding_shape(finding, "crates/core/src/run/exec.rs", "capture_inner"),
            Some("a failure arm only warns: Err(_) => log.warn(\"x\")")
        );
        assert_eq!(
            finding_shape(
                "crates/p/src/f.rs: `rollback`: a failure branch (`if let Err(e) = x {`) returns `Ok(())`",
                "crates/p/src/f.rs",
                "rollback"
            ),
            Some("a failure branch (`if let Err(e) = x {`) returns `Ok(())`")
        );
        // A second warn-only arm in one function is a site of its own, and
        // two arms of the same text are numbered.
        let two = "    fn rollback(&self, ctx: &Context) -> Result<()> {\n        let mut outcome = RollbackOutcome::new(\"x\");\n        match a() {\n            Ok(()) => {}\n            Err(e) => log.warn(&format!(\"a: {e:#}\")),\n        }\n        match b() {\n            Ok(()) => {}\n            Err(e) => log.warn(&format!(\"b: {e:#}\")),\n        }\n        outcome.into_result()\n    }\n";
        let sites: Vec<String> = scan(two)
            .iter()
            .filter_map(|f| finding_shape(f, "crates/p/src/f.rs", "rollback").map(str::to_string))
            .collect();
        assert_eq!(
            sites,
            [
                "a failure arm only warns: Err(e) => log.warn(&format!(\"a: {e:#}\"))",
                "a failure arm only warns: Err(e) => log.warn(&format!(\"b: {e:#}\"))",
            ]
        );
        let same = two.replace("\"b: ", "\"a: ");
        let sites: Vec<String> = scan(&same)
            .iter()
            .filter_map(|f| finding_shape(f, "crates/p/src/f.rs", "rollback").map(str::to_string))
            .collect();
        assert_eq!(
            sites,
            [
                "a failure arm only warns: Err(e) => log.warn(&format!(\"a: {e:#}\")) (site 1 of 2)",
                "a failure arm only warns: Err(e) => log.warn(&format!(\"a: {e:#}\")) (site 2 of 2)",
            ]
        );
        assert_eq!(
            finding_shape(finding, "crates/core/src/run/exec.rs", "capture"),
            None
        );
    }

    /// Every rollback answer that cannot tell an absent target from one the
    /// credential cannot see is built by `CannotShowAbsent::new`, and each
    /// body that builds one hands it to a body that records the target as
    /// absence unproven (or, for the tag's own release, keeps the tag until
    /// `--force`). The other way round, every body that records a target as
    /// absence unproven is a listed recorder, so its message is built by the
    /// same constructor whatever its wording.
    #[test]
    fn every_cannot_tell_answer_is_recorded_as_absence_unproven() {
        use anodizer_core::test_helpers::test_sources::{
            cached_regex, production_corpus, without_comments,
        };
        const PHRASE: &str = "cannot tell an absent target from one this credential cannot see";
        // (source, constructing fn, source, fn that records the status, what it calls)
        const SITES: &[(&str, &str, &str, &str, &str)] = &[
            (
                "crates/stage-release/src/forge_rollback.rs",
                "delete_forge_release",
                "crates/stage-release/src/publisher.rs",
                "tally_release_outcome",
                "absence_unproven(",
            ),
            (
                "crates/stage-release/src/publisher.rs",
                "confirm_release_absent",
                "crates/stage-release/src/publisher.rs",
                "tally_release_outcome",
                "absence_unproven(",
            ),
            (
                "crates/stage-publish/src/cloudsmith/publisher.rs",
                "rollback",
                "crates/stage-publish/src/cloudsmith/publisher.rs",
                "rollback",
                "absence_unproven(",
            ),
            (
                "crates/stage-publish/src/gemfury/publish.rs",
                "delete_version",
                "crates/stage-publish/src/gemfury/publisher.rs",
                "rollback",
                "absence_unproven(",
            ),
            (
                "crates/stage-publish/src/artifactory/rollback.rs",
                "delete_one",
                "crates/stage-publish/src/artifactory/publisher.rs",
                "rollback",
                "absence_unproven(",
            ),
            (
                "crates/stage-publish/src/artifactory/rollback.rs",
                "delete_one",
                "crates/stage-publish/src/uploads.rs",
                "rollback",
                "absence_unproven(",
            ),
            (
                "crates/stage-publish/src/npm/unpublish.rs",
                "confirm_absent",
                "crates/stage-publish/src/npm/publisher.rs",
                "rollback",
                "absence_unproven(",
            ),
            (
                "crates/stage-publish/src/homebrew_core/publisher.rs",
                "revert_direct_commit",
                "crates/stage-publish/src/homebrew_core/publisher.rs",
                "revert_direct_commit",
                "absence_unproven(",
            ),
            (
                "crates/stage-publish/src/dockerhub/mod.rs",
                "rollback",
                "crates/stage-publish/src/dockerhub/mod.rs",
                "rollback",
                "absence_unproven(",
            ),
            (
                "crates/stage-publish/src/iru/publisher.rs",
                "rollback",
                "crates/stage-publish/src/iru/publisher.rs",
                "rollback",
                "absence_unproven(",
            ),
            (
                "crates/stage-publish/src/mcp/publisher.rs",
                "rollback",
                "crates/stage-publish/src/mcp/publisher.rs",
                "rollback",
                "absence_unproven(",
            ),
            (
                "crates/cli/src/commands/tag/rollback/deletion.rs",
                "delete_release_at_tag",
                "crates/cli/src/commands/tag/rollback/deletion.rs",
                "delete_tags",
                "ReleaseCleanup::Unproven if opts.force",
            ),
        ];
        // Bodies that read a `CannotShowAbsent` and pass the answer on to the
        // body that records it, each with that body.
        const RELAYS: &[(&str, &str, &str)] = &[(
            "crates/stage-publish/src/gemfury/publisher.rs",
            "delete_recorded_targets",
            "returns the unproven flag per target to `rollback`",
        )];
        // Bodies that record a target as absence unproven with no cannot-tell
        // answer behind it, each with its reason.
        const UNPROVEN_WITHOUT_ANSWER: &[(&str, &str, &str)] = &[(
            "crates/stage-publish/src/testing.rs",
            "rollback",
            "the fake publisher the rollback tests script to answer unproven",
        )];
        let fn_name = cached_regex(r"\bfn\s+(\w+)");
        let name_of = |body: &str| {
            fn_name
                .captures(body)
                .map_or_else(String::new, |c| c[1].to_string())
        };
        let mut built = std::collections::BTreeSet::new();
        let mut recorded = Vec::new();
        let mut unrecorded_reads = Vec::new();
        let mut phrase_outside = Vec::new();
        let mut unlisted_records = Vec::new();
        for source in production_corpus() {
            let path = source.path.to_string_lossy().replace('\\', "/");
            let Some(at) = path.find("crates/") else {
                continue;
            };
            let path = &path[at..];
            if path != "crates/core/src/publisher.rs"
                && without_comments(&source.text).contains(PHRASE)
            {
                phrase_outside.push(path.to_string());
            }
            for body in &source.bodies {
                let code = without_comments(body);
                let name = name_of(body);
                if code.contains("CannotShowAbsent::new(") && path != "crates/core/src/publisher.rs"
                {
                    built.insert((path.to_string(), name.clone()));
                }
                for (_, _, rec_path, rec_fn, call) in SITES {
                    if path == *rec_path && name == *rec_fn && code.contains(call) {
                        recorded.push((path.to_string(), name.clone()));
                    }
                }
                if code.contains(".absence_unproven(")
                    && path != "crates/core/src/publisher.rs"
                    && !SITES
                        .iter()
                        .any(|(_, _, rp, rf, _)| *rp == path && *rf == name)
                    && !UNPROVEN_WITHOUT_ANSWER
                        .iter()
                        .any(|(p, f, _)| *p == path && *f == name)
                {
                    unlisted_records.push(format!("{path}: {name}"));
                }
                if code.contains("downcast_ref::<anodizer_core::CannotShowAbsent>")
                    && !code.contains("absence_unproven(")
                    && !RELAYS.iter().any(|(p, f, _)| *p == path && *f == name)
                {
                    unrecorded_reads.push(format!("{path}: {name}"));
                }
            }
        }
        assert!(
            phrase_outside.is_empty(),
            "these spell the cannot-tell phrase themselves; build it with \
             anodizer_core::CannotShowAbsent::new so its row is absence unproven: {phrase_outside:?}"
        );
        let listed: std::collections::BTreeSet<(String, String)> = SITES
            .iter()
            .map(|(p, f, ..)| ((*p).to_string(), (*f).to_string()))
            .collect();
        assert_eq!(
            built, listed,
            "every body that builds a CannotShowAbsent is listed in SITES with the body that \
             records it as absence unproven"
        );
        for (_, _, rec_path, rec_fn, call) in SITES {
            assert!(
                recorded.iter().any(|(p, f)| p == rec_path && f == rec_fn),
                "{rec_path}: {rec_fn} no longer calls `{call}`, so a cannot-tell answer is not \
                 recorded as absence unproven"
            );
        }
        assert!(
            unlisted_records.is_empty(),
            "these record a target as absence unproven, and SITES names no CannotShowAbsent \
             answer behind it; build the message with anodizer_core::CannotShowAbsent::new and \
             list the body: {unlisted_records:?}"
        );
        assert!(
            unrecorded_reads.is_empty(),
            "these read a CannotShowAbsent without recording absence_unproven: {unrecorded_reads:?}"
        );
    }
}
