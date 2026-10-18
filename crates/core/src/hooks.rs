use crate::artifact::Artifact;
use crate::config::{self, BeforePublishArtifactFilter, HookEntry};
use crate::log::StageLogger;
use crate::template::{self, TemplateVars};
use anyhow::{Context as _, Result};
use std::collections::{HashMap, HashSet};

/// Render a hook template string through the full Tera engine.
///
/// Hard-bails on render failure: a typo like `{{ .Teg }}` in a hook command
/// would otherwise execute literal `{{ .Teg }}` and produce a confusing
/// shell error rather than a clear template diagnostic.
fn render_hook_template(template: &str, vars: &TemplateVars, label: &str) -> Result<String> {
    template::render(template, vars)
        .with_context(|| format!("{} hook: render template '{}'", label, template))
}

/// Cross-cutting inputs for [`run_hooks`] that stay constant across every
/// hook in a single invocation. Bundled into one struct so call sites read
/// as named fields instead of a run of positional `bool` / `Option`
/// arguments. Cheap to pass by value — every field is `Copy`.
#[derive(Clone, Copy)]
pub struct HookRunContext<'a> {
    /// Log each hook command instead of executing it.
    pub dry_run: bool,
    /// Sink for status lines and captured command output.
    pub log: &'a StageLogger,
    /// When set, hook `cmd` / `dir` / `env` / `if` are Tera-expanded with
    /// these vars before execution, supporting
    /// conditionals, filters, and `{{ .Env.VAR }}`. `None` runs the literal
    /// command with no rendering.
    pub template_vars: Option<&'a TemplateVars>,
    /// The active build's per-target `builds[].env` map (already
    /// rendered/expanded by the build planner). It layers BETWEEN the
    /// inherited process env (base) and each hook's own `env:` (most
    /// specific) — hook `env:` entries are appended after the build env,
    /// so a key present
    /// in both resolves to the hook value. `None` (the default via
    /// [`HookRunContext::new`]) at non-build hook sites — they have no
    /// build env.
    pub build_env: Option<&'a std::collections::HashMap<String, String>>,
    /// Extra environment variables the hook site injects into the hook
    /// process (e.g. the `ANODIZER_*` failure-context vars set by publish
    /// `on_error` hooks). The env channel exists so untrusted values (error
    /// bodies, remote stderr) reach hooks WITHOUT being interpolated into
    /// the shell command string, where shell metacharacters would be
    /// command injection. Layered after `build_env` and before each hook's
    /// own `env:` entries, so hook `env:` still wins on key conflicts.
    pub extra_env: Option<&'a [(String, String)]>,
}

impl<'a> HookRunContext<'a> {
    /// Context for a non-build hook run (the common case): no per-target
    /// `build_env`. Build sites construct the struct directly and set
    /// [`HookRunContext::build_env`].
    pub fn new(
        dry_run: bool,
        log: &'a StageLogger,
        template_vars: Option<&'a TemplateVars>,
    ) -> Self {
        Self {
            dry_run,
            log,
            template_vars,
            build_env: None,
            extra_env: None,
        }
    }

    /// Attach site-injected env vars (see [`HookRunContext::extra_env`]).
    pub fn with_extra_env(mut self, extra_env: &'a [(String, String)]) -> Self {
        self.extra_env = Some(extra_env);
        self
    }
}

/// Execute a list of shell hook commands.
///
/// In dry-run mode, log but do not execute.
/// Supports both simple string hooks and structured hooks with cmd/dir/env/output.
///
/// Note: Rust's `Command` inherits the process environment by default.
/// Pipeline env vars (VERSION, TAG, etc.) should be set in the process
/// environment before calling `run_hooks`, which `setup_env()` handles. See
/// [`HookRunContext`] for how `template_vars` and `build_env` are applied.
///
/// `key` is the config path of the list (`before.hooks`,
/// `crates[0].builds[0].hooks.pre`), so a hook killed at its time limit
/// names the key that raises it, the same key the config check names.
pub fn run_hooks(
    hooks: &[HookEntry],
    label: &str,
    key: &config::HookListKey,
    ctx: HookRunContext<'_>,
) -> Result<()> {
    run_hooks_inner(hooks, label, key, 0, ctx, HookResultLine::Status).map(|_| ())
}

/// First line of a (rendered) hook command, truncated for a single-line status
/// echo. Keeps a multi-line or very long hook from flooding the default log
/// while still naming WHICH hook ran.
fn hook_cmd_summary(cmd: &str) -> String {
    const MAX: usize = 80;
    let first = cmd.lines().next().unwrap_or("").trim();
    if first.chars().count() > MAX {
        let truncated: String = first.chars().take(MAX).collect();
        format!("{truncated}…")
    } else {
        first.to_string()
    }
}

/// How [`run_hooks_inner`] reports the per-entry `ran <label> hook` result.
/// All three modes log exactly one line per executed entry; they differ only
/// in level and wording so a caller that prints its own single summary line
/// does not produce a second default-visible line for the same hook.
#[derive(Clone, Copy)]
enum HookResultLine<'a> {
    /// Default-visible per-hook status line naming WHICH hook ran (the
    /// lifecycle `before:` / `after:` sites and the standalone case).
    Status,
    /// A per-artifact `before_publish` iteration: demote to verbose and name
    /// the artifact; the caller prints one default summary over all artifacts.
    PerArtifact(&'a str),
    /// Run-once: demote to verbose with no artifact; the caller prints the one
    /// default summary line, so the inner echo must NOT also hit `status`.
    Suppressed,
}

/// [`run_hooks`] with control over how the per-entry result line is reported
/// (see [`HookResultLine`]). The verbose-suppressing modes converge every
/// caller that prints its own single summary onto the SAME inner runner, so the
/// joined hook command is never echoed at `status` and the default level shows
/// exactly one RESULT line per hook.
///
/// Returns `true` when at least one entry executed (reached the run past the
/// `if:` gate) and `false` when every entry was `if:`-skipped. Dry-run counts
/// as executed.
///
/// `first_index` is the index of `hooks[0]` in the list `key` names, so a
/// caller running one entry at a time names the entry's own index.
fn run_hooks_inner(
    hooks: &[HookEntry],
    label: &str,
    key: &config::HookListKey,
    first_index: usize,
    ctx: HookRunContext<'_>,
    result_line: HookResultLine<'_>,
) -> Result<bool> {
    let HookRunContext {
        dry_run,
        log,
        template_vars,
        build_env,
        extra_env,
    } = ctx;
    let mut executed = false;
    for (index, hook) in hooks.iter().enumerate() {
        let (raw_cmd, raw_dir, env, output_flag, if_cond, timeout) = match hook {
            HookEntry::Simple(s) => (s.as_str(), None, None, None, None, None),
            HookEntry::Structured(h) => (
                h.cmd.as_str(),
                h.dir.as_deref(),
                h.env.as_ref(),
                h.output,
                h.if_condition.as_deref(),
                h.timeout.as_ref(),
            ),
        };

        if let Some(tv) = template_vars {
            let proceed = config::evaluate_if_condition(if_cond, &format!("{label} hook"), |t| {
                render_hook_template(t, tv, label)
            })?;
            if !proceed {
                tracing::debug!(
                    label = label,
                    cmd = raw_cmd,
                    "skipped hook — `if` condition evaluated falsy"
                );
                continue;
            }
        } else if let Some(cond) = config::active_if_gate(if_cond) {
            // Without template_vars there's no way to render — treat the gate
            // as proceed unless the literal condition is explicitly falsy.
            // `active_if_gate` folds the absent, empty and blank spellings
            // into the "no gate set" no-op the template path above gets from
            // `evaluate_if_condition`; only `false`/`0`/`no`, in any letter case,
            // skip here.
            if config::is_if_falsy(cond) {
                tracing::debug!(
                    label = label,
                    cmd = raw_cmd,
                    "skipped hook — literal `if` condition is falsy"
                );
                continue;
            }
        }

        // The hook's `env:` renders first, each entry seeing the ones above
        // it, and `dir:` and `cmd:` then render with that env overlaid, so a
        // command can read a variable its own `env:` defined.
        let expanded_env: Option<Vec<(String, String)>> = match env {
            Some(envs) => {
                let pairs = if let Some(tv) = template_vars {
                    config::render_env_entries(envs, |s, so_far| {
                        render_hook_template(s, &tv.with_env_overlay(so_far), label)
                    })
                    .with_context(|| format!("{label} hook: render env entries"))?
                } else {
                    config::parse_env_entries(envs)
                        .with_context(|| format!("{label} hook: parse env entries"))?
                };
                Some(pairs)
            }
            None => None,
        };
        let hook_vars =
            template_vars.map(|tv| tv.with_env_overlay(expanded_env.as_deref().unwrap_or(&[])));

        let cmd_str = if let Some(tv) = &hook_vars {
            render_hook_template(raw_cmd, tv, label)?
        } else {
            raw_cmd.to_string()
        };

        let dir_str = match raw_dir {
            Some(d) => Some(if let Some(tv) = &hook_vars {
                render_hook_template(d, tv, label)?
            } else {
                d.to_string()
            }),
            None => None,
        };

        executed = true;

        // The command's effective environment, in the precedence the child
        // receives it: process env (inherited) < build env < extra env < the
        // hook's own `env:`. A secret any of those layers interpolated into
        // `cmd:` is now literal text in `cmd_str`, so every rendered form that
        // reaches a log line or an error chain is masked against that env.
        // `cmd_str` itself is what runs.
        let mut effective_env: Vec<(String, String)> = std::env::vars().collect();
        if let Some(be) = build_env {
            effective_env.extend(be.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        if let Some(ee) = extra_env {
            effective_env.extend(ee.iter().cloned());
        }
        if let Some(ref envs) = expanded_env {
            effective_env.extend(envs.iter().cloned());
        }
        let child_path = effective_env
            .iter()
            .rev()
            .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
            .map(|(_, v)| std::ffi::OsString::from(v));
        let redacting_log = log.clone().with_env(effective_env);
        let safe_cmd = redacting_log.redact(&cmd_str);

        if dry_run {
            log.status(&format!(
                "(dry-run) would run {} hook via `{}`",
                label, safe_cmd
            ));
        } else {
            let mut command = crate::tool_detect::shell_command(&cmd_str, child_path.as_deref())
                .with_context(|| format!("{label} hook: write the script for cmd.exe"))?;
            let shell = command.shell();
            log.verbose(&format!("running {label} hook through {shell}: {safe_cmd}"));
            // Hooks inherit the host env so toolchain env vars (PATH, MSVC
            // INCLUDE/LIB, RUSTUP_HOME) flow through. Secret leakage is gated
            // by `redacting_log` on every line this function emits.
            if let Some(ref d) = dir_str {
                command.current_dir(d);
            }
            // Precedence: process env (inherited, base) < build env
            // < extra env < hook env. Apply the per-target build env first so
            // a same-key hook `env:` entry below overrides it (the
            // `append(buildEnv, hook.Env...)`).
            if let Some(be) = build_env {
                for (k, v) in be {
                    command.env(k, v);
                }
            }
            if let Some(ee) = extra_env {
                for (k, v) in ee {
                    command.env(k, v);
                }
            }
            if let Some(ref envs) = expanded_env {
                for (k, v) in envs {
                    command.env(k, v);
                }
            }
            // Run via the shared helper: captures stdout+stderr, shows
            // them on failure, and (at verbose) streams the hook's output
            // live so a long-running before/after hook shows progress. Hook
            // output may contain secrets from the inherited host env, so the
            // helper logger carries the whole effective env for redaction —
            // a superset of the process env alone.
            let hook_label = format!("{label} hook (through {shell}): {safe_cmd}");
            let output = if crate::run::ToolLimit::bounds_a_terminal_prompt() {
                let timeout_key = key.timeout_key(first_index + index);
                let limit = crate::run::ToolLimit::new(
                    hook_label,
                    timeout_key,
                    timeout,
                    config::StructuredHook::DEFAULT_TIMEOUT,
                );
                command.run_limited(&limit, &redacting_log, "running the hook")?
            } else {
                run_hook_at_the_terminal(&mut command, &redacting_log, &hook_label)?
            };

            match result_line {
                HookResultLine::PerArtifact(name) => {
                    log.verbose(&format!("ran {label} hook '{safe_cmd}' on {name}"))
                }
                // Run-once: the caller emits the single default summary, so the
                // joined command stays at verbose — never echoed at `status`.
                HookResultLine::Suppressed => {
                    log.verbose(&format!("ran {label} hook '{safe_cmd}' once"))
                }
                HookResultLine::Status => {
                    // Name WHICH hook ran so several `before:`/`after:` entries
                    // produce distinct default lines instead of N identical
                    // "ran before hook" echoes.
                    let hook_name = hook_cmd_summary(&safe_cmd);
                    log.status(&format!("ran {label} hook: {hook_name}"));
                }
            }

            // When output flag is true, echo the hook's (redacted) stdout as a
            // `[hook output]` summary line — but NOT at verbose, where the run
            // helper already teed that stdout live; echoing again would print
            // it twice. The summary exists precisely for the non-verbose case
            // where the live stream is suppressed.
            if output_flag == Some(true) && !log.is_verbose() {
                let redacted_stdout =
                    redacting_log.redact(&String::from_utf8_lossy(&output.stdout));
                if !redacted_stdout.trim().is_empty() {
                    log.status(&format!("[hook output] {}", redacted_stdout.trim())); // status-ok: opt-in hook stdout summary, only emitted when output: true and non-verbose
                }
            }
        }
    }
    Ok(executed)
}

/// Run a hook while anodizer holds the terminal foreground. A timed child
/// runs in a process group of its own, and a terminal read from outside the
/// foreground group stops it, so a hook that prompts would hang until the
/// kill; the operator at the terminal ends it instead.
fn run_hook_at_the_terminal(
    command: &mut crate::tool_detect::ShellCommand,
    log: &StageLogger,
    label: &str,
) -> Result<std::process::Output> {
    command.run_checked(log, label)
}

/// Pipeline stage that runs `config.before_publish.hooks` immediately
/// before any publisher dispatches.
///
/// Sits between the integrity stages (sign / checksum) and the publish
/// phase (release / publish / blob / snapcraft-publish). A non-zero hook
/// exit aborts the release before any publisher writes to a registry,
/// giving operators a last-chance hook for smoke tests, antivirus scans,
/// or external state staging against the staged dist tree.
///
/// Each `hooks[*]` entry runs **once per matching artifact** (the
/// Pro `before_publish:` semantics). For each entry:
///
/// 1. Resolve the entry's `ids:` + `artifacts:` filters and visit
///    `ctx.artifacts.all()` for matches.
/// 2. For each match, bind per-artifact template variables
///    (`ArtifactPath`, `ArtifactName`, `ArtifactExt`, `Os`, `Arch`,
///    plus `ArtifactID` / `ArtifactKind` for parity with the publisher
///    template variables) and render `cmd` / `dir` / `env` / `if`.
/// 3. Execute the rendered hook (or log it under `--dry-run`).
///
/// `HookEntry::Simple` (bare string) implies `artifacts: all` and no
/// `ids:` filter — it runs against every registered artifact. Zero
/// matching artifacts means the hook runs zero times (the lifecycle
/// semantics of `before:` / `after:` do not apply here).
///
/// Honors `--skip=before-publish`: when set, the pipeline's generic
/// skip handling fires before `run` is invoked, so this stage never
/// executes.
pub struct BeforePublishStage;

impl crate::stage::Stage for BeforePublishStage {
    fn name(&self) -> &str {
        "before-publish"
    }

    fn run(&self, ctx: &mut crate::context::Context) -> Result<()> {
        let log = ctx.logger("before-publish");
        let dry_run = ctx.is_dry_run();
        before_publish_stage_inner(ctx, dry_run, &log, &crate::crate_scope::resolve_crate_tag)
    }
}

/// Body of `BeforePublishStage::run` with an injectable per-crate tag
/// resolver. Production passes [`crate::crate_scope::resolve_crate_tag`];
/// tests inject a fixed-tag closure so the full stage (global + per-crate
/// passes) can be exercised without a git fixture.
fn before_publish_stage_inner(
    ctx: &mut crate::context::Context,
    dry_run: bool,
    log: &StageLogger,
    resolve_tag: &dyn Fn(&crate::context::Context, &crate::config::CrateConfig) -> Option<String>,
) -> Result<()> {
    // 1. Global `before_publish:` — fires over the full artifact set. A
    //    per-artifact entry renders, and reads its `if:`, in the scope of
    //    the artifact's crate; a `run_once` entry in the release owner's,
    //    as the root hook lanes do.
    if let Some((hooks, key)) = ctx.config.before_publish.as_ref().and_then(|c| {
        c.hooks
            .as_ref()
            .filter(|h| !h.is_empty())
            .map(|h| (h, ctx.config.block_hook_key("before_publish", c)))
    }) {
        let once_vars = crate::crate_scope::release_owner_vars(ctx)?;
        let artifacts: Vec<Artifact> = ctx.artifacts.all().to_vec();
        let mut crate_vars: HashMap<String, TemplateVars> = HashMap::new();
        for artifact in &artifacts {
            if !artifact.crate_name.is_empty() && !crate_vars.contains_key(&artifact.crate_name) {
                let vars =
                    crate::crate_scope::crate_scoped_vars_if_tagged(ctx, &artifact.crate_name)?;
                crate_vars.insert(artifact.crate_name.clone(), vars);
            }
        }
        let untagged: HashSet<String> = crate_vars
            .keys()
            .filter(|name| crate::crate_scope::crate_tag_unresolved(ctx, name))
            .cloned()
            .collect();
        let ctx_ref: &crate::context::Context = ctx;
        let warn_untagged = |name: &str| crate::entry_gate::warn_untagged_once(ctx_ref, name);
        let scopes = BeforePublishScopes {
            once: &once_vars,
            per_crate: &crate_vars,
            fallback: ctx_ref.template_vars(),
            untagged: &untagged,
            warn_untagged: &warn_untagged,
        };
        for (index, entry) in hooks.iter().enumerate() {
            let entry_key = EntryKey { list: &key, index };
            run_before_publish_entry_scoped(entry, entry_key, &artifacts, dry_run, log, &scopes)?;
        }
    }

    // 2. Per-crate `before_publish:` — fires once per selected crate that
    //    declares the block, scoped to that crate's own template vars
    //    (`Version` / `Tag` / `ProjectName`) and restricted to that crate's
    //    artifacts. Works in workspace per-crate mode (each crate's hooks
    //    run before its publishers) and in publish-only per-crate mode
    //    (the stage re-runs per crate, with a single selected crate). A
    //    single-crate / lockstep config with no per-crate block is a no-op.
    run_per_crate_before_publish_with_resolver(ctx, dry_run, log, resolve_tag)
}

/// Which per-crate lifecycle hook block ([`BeforeCrateStage`] /
/// [`AfterCrateStage`]) to run.
#[derive(Clone, Copy)]
enum CrateLifecycleKind {
    /// `crates[].before` — fires at the pipeline HEAD (after version/tag
    /// anchoring, before the build) for each crate.
    Before,
    /// `crates[].after` — fires at the pipeline TAIL (after publish) for
    /// each crate.
    After,
}

impl CrateLifecycleKind {
    /// Stage name + hook label. Matches the top-level `before:` / `after:`
    /// labels so the per-crate and top-level hooks read identically in
    /// logs and so the pipeline's `--skip=before` / `--skip=after` gate
    /// (keyed on `Stage::name`) suppresses both with one flag.
    fn label(self) -> &'static str {
        match self {
            CrateLifecycleKind::Before => "before",
            CrateLifecycleKind::After => "after",
        }
    }

    /// The per-crate hook block this kind reads from a `CrateConfig`.
    fn block(self, c: &crate::config::CrateConfig) -> Option<&crate::config::HooksConfig> {
        match self {
            CrateLifecycleKind::Before => c.before.as_ref(),
            CrateLifecycleKind::After => c.after.as_ref(),
        }
    }
}

/// Pipeline stage that runs each selected crate's `crates[].before` hooks
/// at the HEAD of a full release pipeline (after version/tag anchoring,
/// before the build stage), scoped to that crate's own template vars.
///
/// This is the full-release counterpart of the publish-only per-crate
/// loop's lifecycle hooks (`run_per_crate_lifecycle_hooks`). A plain
/// `anodizer release` on a workspace-per-crate (or lockstep-with-multiple-
/// publisher-crates) config runs as ONE pipeline pass with no Rust-level
/// per-crate loop, so without this stage `crates[].before` would silently
/// no-op there — even though `crates[].before_publish` and the publishers
/// DO iterate per crate internally. This stage closes that gap by
/// iterating the selected crates the SAME way [`BeforePublishStage`] does
/// (`crate::crate_scope::with_crate_scope` + the `selected_crates` filter,
/// empty = all configured crates).
///
/// Single-crate (no `crates:` block) → no-op. Honors `--skip=before` via
/// the pipeline's generic skip gate, keyed on this stage's `name()`.
///
/// Not added to `build_publish_only_pipeline`: publish-only's per-crate
/// loop re-anchors each crate's `Version`/`Tag` from its preserved
/// `context.json` (not a fresh git tag lookup) and fires before/after via
/// `run_per_crate_lifecycle_hooks` against those already-anchored vars.
/// A `with_crate_scope`-based stage would re-resolve the tag from git and
/// could fail or stamp a divergent version, so the two paths are kept
/// distinct by design — see that function's docs and the pipeline builder.
pub struct BeforeCrateStage;

impl crate::stage::Stage for BeforeCrateStage {
    fn name(&self) -> &str {
        "before"
    }

    fn run(&self, ctx: &mut crate::context::Context) -> Result<()> {
        let log = ctx.logger("before");
        let dry_run = ctx.is_dry_run();
        run_per_crate_lifecycle(ctx, CrateLifecycleKind::Before, dry_run, &log)
    }
}

/// Pipeline stage that runs each selected crate's `crates[].after` hooks at
/// the TAIL of a full release pipeline (after publish), scoped to that
/// crate's own template vars. Tail counterpart of [`BeforeCrateStage`];
/// see that stage's docs for the full-release vs publish-only rationale.
///
/// Honors `--skip=after` via the pipeline's generic skip gate.
pub struct AfterCrateStage;

impl crate::stage::Stage for AfterCrateStage {
    fn name(&self) -> &str {
        "after"
    }

    fn run(&self, ctx: &mut crate::context::Context) -> Result<()> {
        let log = ctx.logger("after");
        let dry_run = ctx.is_dry_run();
        run_per_crate_lifecycle(ctx, CrateLifecycleKind::After, dry_run, &log)
    }
}

/// Run the per-crate `before` / `after` lifecycle hooks for every selected
/// crate that declares the block, each rendered against that crate's own
/// scoped template vars (`Version` / `Tag` / `ProjectName`) via
/// [`crate::crate_scope::with_crate_scope`].
///
/// Crate selection mirrors [`run_per_crate_before_publish_with_resolver`]:
/// a non-empty `ctx.options.selected_crates` (explicit `--crate` subset)
/// restricts the set; an empty selection iterates the whole crate universe
/// (top-level `crates:` plus every `workspaces[].crates` entry). A crate
/// with no matching hook block contributes nothing. Single-crate / lockstep
/// configs with no per-crate block are a no-op.
fn run_per_crate_lifecycle(
    ctx: &mut crate::context::Context,
    kind: CrateLifecycleKind,
    dry_run: bool,
    log: &StageLogger,
) -> Result<()> {
    run_per_crate_lifecycle_with_resolver(
        ctx,
        kind,
        dry_run,
        log,
        &crate::crate_scope::resolve_crate_tag,
    )
}

/// [`run_per_crate_lifecycle`] with an injectable tag resolver so tests can
/// exercise the per-crate scoping without a git fixture (production passes
/// [`crate::crate_scope::resolve_crate_tag`]). Mirrors
/// [`run_per_crate_before_publish_with_resolver`].
fn run_per_crate_lifecycle_with_resolver(
    ctx: &mut crate::context::Context,
    kind: CrateLifecycleKind,
    dry_run: bool,
    log: &StageLogger,
    resolve_tag: &dyn Fn(&crate::context::Context, &crate::config::CrateConfig) -> Option<String>,
) -> Result<()> {
    let label = kind.label();
    // Collect the (crate, hooks) pairs up-front so the per-crate scope can
    // take a `&mut Context` without holding a borrow on `ctx.config`.
    let selected = &ctx.options.selected_crates;
    let pending: Vec<(
        crate::config::CrateConfig,
        Vec<HookEntry>,
        config::HookListKey,
    )> = ctx
        .config
        .selected_crates(selected)
        .into_iter()
        .filter_map(|c| {
            kind.block(c).and_then(|b| {
                b.hooks.as_ref().filter(|h| !h.is_empty()).map(|h| {
                    let key = ctx.config.crate_block_hook_key(&c.name, label, b);
                    (c.clone(), h.clone(), key)
                })
            })
        })
        .collect();

    for (crate_cfg, hooks, key) in pending {
        with_hook_crate_scope(ctx, &crate_cfg, resolve_tag, |ctx| {
            run_hooks(
                &hooks,
                label,
                &key,
                HookRunContext::new(dry_run, log, Some(ctx.template_vars())),
            )
        })?;
    }
    Ok(())
}

/// Run a crate's hooks in its own tag scope. A snapshot or a nightly needs
/// no tag: its hooks take the run's own version, with `CrateName` set to the
/// crate, as [`crate::crate_scope::own_crate_scope_if_tagged`] does.
fn with_hook_crate_scope<T>(
    ctx: &mut crate::context::Context,
    crate_cfg: &crate::config::CrateConfig,
    resolve_tag: &dyn Fn(&crate::context::Context, &crate::config::CrateConfig) -> Option<String>,
    body: impl FnOnce(&mut crate::context::Context) -> Result<T>,
) -> Result<T> {
    if !ctx.is_snapshot() && !ctx.is_nightly() {
        return crate::crate_scope::with_crate_scope(ctx, crate_cfg, resolve_tag, body);
    }
    let mut scope = crate::crate_scope::CrateScope::named(ctx, &crate_cfg.name);
    body(&mut scope)
}

/// Run the per-crate `before_publish:` hooks for every selected crate that
/// declares the block. Each crate's hooks render against its own scoped
/// template vars (via [`crate::crate_scope::with_crate_scope`]) and iterate
/// only that crate's artifacts.
///
/// Crate selection: when `ctx.options.selected_crates` is non-empty (an
/// explicit `--crate` subset, or the publish-only per-crate loop's single
/// entry) only those crates are considered; otherwise the whole crate
/// universe is (top-level `crates:` plus every `workspaces[].crates` entry).
/// A crate with no per-crate `before_publish` block contributes nothing.
///
/// Takes an injectable tag resolver so tests can exercise the per-crate
/// scoping without a git fixture (production passes
/// [`crate::crate_scope::resolve_crate_tag`] via
/// [`before_publish_stage_inner`]). Mirrors the `with_published_crate_scope`
/// test hook used by the publisher stages.
fn run_per_crate_before_publish_with_resolver(
    ctx: &mut crate::context::Context,
    dry_run: bool,
    log: &StageLogger,
    resolve_tag: &dyn Fn(&crate::context::Context, &crate::config::CrateConfig) -> Option<String>,
) -> Result<()> {
    // Collect the (crate, hooks) pairs up-front so the per-crate scope can take
    // a `&mut Context` without holding a borrow on `ctx.config`.
    let selected = &ctx.options.selected_crates;
    let pending: Vec<(
        crate::config::CrateConfig,
        Vec<HookEntry>,
        config::HookListKey,
    )> = ctx
        .config
        .selected_crates(selected)
        .into_iter()
        .filter_map(|c| {
            c.before_publish.as_ref().and_then(|b| {
                b.hooks.as_ref().filter(|h| !h.is_empty()).map(|h| {
                    let key = ctx
                        .config
                        .crate_block_hook_key(&c.name, "before_publish", b);
                    (c.clone(), h.clone(), key)
                })
            })
        })
        .collect();

    for (crate_cfg, hooks, key) in pending {
        let crate_name = crate_cfg.name.clone();
        with_hook_crate_scope(ctx, &crate_cfg, resolve_tag, |ctx| {
            let base_vars = ctx.template_vars().clone();
            // Only this crate's artifacts — a per-crate hook must not see a
            // sibling crate's packages (the `ids:` / `artifacts:` filters
            // still apply on top).
            let artifacts: Vec<Artifact> = ctx
                .artifacts
                .all()
                .iter()
                .filter(|a| a.crate_name == crate_name)
                .cloned()
                .collect();
            for (index, entry) in hooks.iter().enumerate() {
                let entry_key = EntryKey { list: &key, index };
                run_before_publish_entry(entry, entry_key, &artifacts, dry_run, log, &base_vars)?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// Iterate `artifacts` for a single `before_publish[*]` entry, executing
/// the hook command once per match with per-artifact template variables
/// bound. Returns `Err` on first hook failure so the pipeline aborts
/// before any publisher dispatches.
/// One `before_publish:` entry's place in its list, which names the key
/// that raises its time limit.
#[derive(Clone, Copy)]
struct EntryKey<'a> {
    list: &'a config::HookListKey,
    index: usize,
}

/// The variables a top-level `before_publish:` entry renders with.
struct BeforePublishScopes<'a> {
    /// A `run_once` entry's: the release owner's scope.
    once: &'a TemplateVars,
    /// A per-artifact entry's, by the artifact's crate.
    per_crate: &'a HashMap<String, TemplateVars>,
    /// An artifact that names no crate.
    fallback: &'a TemplateVars,
    /// Separately tagged crates with no release tag: their scope holds no
    /// version of their own, so a templated `if:` is read as active, as
    /// [`crate::entry_gate::entry_gate`] reads a publisher entry's gate.
    untagged: &'a HashSet<String>,
    /// Warns once per crate that its templated gate was read as active.
    warn_untagged: &'a dyn Fn(&str),
}

/// [`run_before_publish_entry_scoped`] with one set of variables for the
/// whole entry: a crate's own `before_publish:` block, already in its scope.
fn run_before_publish_entry(
    entry: &HookEntry,
    entry_key: EntryKey<'_>,
    artifacts: &[Artifact],
    dry_run: bool,
    log: &StageLogger,
    base_vars: &TemplateVars,
) -> Result<()> {
    let per_crate = HashMap::new();
    let untagged = HashSet::new();
    let scopes = BeforePublishScopes {
        once: base_vars,
        per_crate: &per_crate,
        fallback: base_vars,
        untagged: &untagged,
        warn_untagged: &|_| {},
    };
    run_before_publish_entry_scoped(entry, entry_key, artifacts, dry_run, log, &scopes)
}

fn run_before_publish_entry_scoped(
    entry: &HookEntry,
    entry_key: EntryKey<'_>,
    artifacts: &[Artifact],
    dry_run: bool,
    log: &StageLogger,
    scopes: &BeforePublishScopes<'_>,
) -> Result<()> {
    let (cmd_label, ids_filter, kind_filter, run_once) = match entry {
        HookEntry::Simple(s) => (s.as_str(), None, BeforePublishArtifactFilter::All, false),
        HookEntry::Structured(h) => (
            h.cmd.as_str(),
            h.ids.as_deref(),
            h.artifacts.unwrap_or(BeforePublishArtifactFilter::All),
            h.run_once,
        ),
    };

    // run_once: fire the command a single time with run-level vars, not bound
    // to any artifact. The `ids` / `artifacts` filters and `$ANODIZER_ARTIFACT`
    // are per-artifact concepts that don't apply — the command iterates the
    // dist dir itself. Same single-invocation shape as the run-once `before:`
    // lifecycle hook (one entry, run-level vars, one default status line).
    if run_once {
        let single = std::slice::from_ref(entry);
        // Suppress the inner per-hook line to verbose so the run-once path emits
        // exactly ONE default RESULT line (the summary below) and never echoes
        // the joined hook command at `status` — converging on the same
        // verbose-demoting inner runner the per-artifact path uses.
        run_hooks_inner(
            single,
            "before-publish",
            entry_key.list,
            entry_key.index,
            HookRunContext::new(dry_run, log, Some(scopes.once)),
            HookResultLine::Suppressed,
        )?;
        if !dry_run {
            // Summarize the command (first line, truncated) so the default line
            // names WHICH hook ran without echoing a full multi-line / very-long
            // joined bash one-liner — the command detail stays at verbose.
            let hook_name = hook_cmd_summary(cmd_label);
            log.status(&format!("ran before-publish hook: {hook_name} (once)")); // status-ok: run-once summary
        }
        return Ok(());
    }

    let mut ran = 0usize;
    for artifact in artifacts {
        if !hook_filters_take(kind_filter, ids_filter, artifact) {
            continue;
        }

        let mut vars = scopes
            .per_crate
            .get(&artifact.crate_name)
            .unwrap_or(scopes.fallback)
            .clone();
        bind_per_artifact_vars(&mut vars, artifact);
        // Export the artifact filename as `$ANODIZER_ARTIFACT` (same value as the
        // `{{ .ArtifactName }}` template var) so a hook `cmd` can read it from the
        // process environment — unquoted and injection-safe — as documented. Uses
        // the same `with_extra_env` channel on_error / on_rollback use for their
        // `ANODIZER_*` vars. Bound ONLY in this per-artifact path; the run_once
        // branch above never sets it (per the documented contract).
        let artifact_env = [("ANODIZER_ARTIFACT".to_string(), artifact.name().to_string())];
        // Reuse the existing single-entry runner so dry-run, output capture,
        // env allow-list, redaction, and `if:` evaluation behave identically
        // to the lifecycle hook sites — only the per-artifact iteration is
        // new here.
        let ungated;
        let single = match entry {
            HookEntry::Structured(h)
                if scopes.untagged.contains(&artifact.crate_name)
                    && config::active_if_gate(h.if_condition.as_deref())
                        .is_some_and(crate::entry_gate::template_reads_version) =>
            {
                (scopes.warn_untagged)(&artifact.crate_name);
                let mut h = h.clone();
                h.if_condition = None;
                ungated = [HookEntry::Structured(h)];
                &ungated[..]
            }
            _ => std::slice::from_ref(entry),
        };
        // before_publish hooks are not build hooks — no per-target build env.
        // Naming the artifact demotes the per-iteration "ran" echo to verbose
        // so the default-level result is the one summary line below.
        let executed = run_hooks_inner(
            single,
            "before-publish",
            entry_key.list,
            entry_key.index,
            HookRunContext::new(dry_run, log, Some(&vars)).with_extra_env(&artifact_env),
            HookResultLine::PerArtifact(artifact.name()),
        )?;
        // An `if:`-skipped artifact reaches no command, so it must not inflate
        // the summary count (which would contradict the verbose per-artifact
        // lines that only print for executed runs).
        if executed {
            ran += 1;
        }
    }

    if !dry_run && ran > 0 {
        let suffix = if ran == 1 { "" } else { "s" };
        log.status(&format!(
            "ran before-publish hook '{cmd_label}' over {ran} artifact{suffix}"
        )); // status-ok: once-per-hook summary; per-artifact detail is verbose
    }
    Ok(())
}

/// Whether a per-artifact `before_publish:` hook with these filters takes
/// `artifact`: its kind passes `artifacts:`, and its `id` metadata is one of
/// `ids:` when the hook sets them.
fn hook_filters_take(
    kind: BeforePublishArtifactFilter,
    ids: Option<&[String]>,
    artifact: &Artifact,
) -> bool {
    let id = artifact
        .metadata
        .get("id")
        .map(String::as_str)
        .unwrap_or("");
    kind.matches(artifact.kind) && ids.is_none_or(|ids| ids.iter().any(|a| a == id))
}

/// The crates whose artifacts a per-artifact `before_publish:` hook runs
/// for, so a reader of its `if:` (`check config`, naming an untagged crate)
/// reads the crates the stage would. With the run's artifacts registered,
/// the crates of the artifacts the hook takes, through the stage's own
/// filter. Before they exist: every crate for a hook with no `ids:` and no
/// `artifacts:` filter, else the crates whose config builds what the
/// filters take ([`crate::crate_scope::config_packing_owners`], `ids:`
/// read as build ids, an `archive` or `binary` filter read as the archives
/// or the binaries a crate builds). Empty for a `run_once` hook, which is
/// bound to no artifact.
pub fn before_publish_hook_crates(
    ctx: &crate::context::Context,
    hook: &config::StructuredHook,
) -> Vec<String> {
    use crate::crate_scope::{EntryPacks, PackedOutput};
    if hook.run_once {
        return Vec::new();
    }
    let kind = hook.artifacts.unwrap_or(BeforePublishArtifactFilter::All);
    let ids = hook.ids.as_deref();
    let registered = ctx.artifacts.all();
    if !registered.is_empty() {
        let mut crates: Vec<String> = Vec::new();
        for a in registered {
            if hook_filters_take(kind, ids, a) && !crates.contains(&a.crate_name) {
                crates.push(a.crate_name.clone());
            }
        }
        return crates;
    }
    let universe = ctx.config.repository_universe();
    if ids.is_none() && kind == BeforePublishArtifactFilter::All {
        return universe.iter().map(|c| c.name.clone()).collect();
    }
    let output = match kind {
        BeforePublishArtifactFilter::Archive => PackedOutput::Archives,
        BeforePublishArtifactFilter::Binary => PackedOutput::Binaries,
        _ => PackedOutput::Anything,
    };
    let packs = EntryPacks {
        artifact: |_| true,
        output,
    };
    crate::crate_scope::config_packing_owners(&ctx.config, ids, &packs)
}

/// Bind per-artifact template variables onto `vars` for a single
/// `before_publish:` iteration. Mirrors the publisher-side template
/// variables (`crates/cli/src/commands/publisher.rs::build_publisher_command`)
/// so user templates work identically across `publishers:` and
/// `before_publish:`.
fn bind_per_artifact_vars(vars: &mut TemplateVars, artifact: &Artifact) {
    vars.set("ArtifactPath", &artifact.path.to_string_lossy());
    vars.set("ArtifactName", artifact.name());
    vars.set("ArtifactExt", &artifact.ext());
    vars.set("ArtifactKind", artifact.kind.as_str());
    vars.set(
        "ArtifactID",
        artifact
            .metadata
            .get("id")
            .map(String::as_str)
            .unwrap_or(""),
    );
    crate::archive_name::seed_artifact_target_vars(
        vars,
        artifact.target.as_deref(),
        artifact.metadata.get("amd64_variant").map(String::as_str),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::StructuredHook;
    #[cfg(feature = "test-helpers")]
    use crate::log::LogLevel;
    use crate::log::{StageLogger, Verbosity};
    use crate::test_helpers::shell_script::HookShell;
    use std::collections::HashMap;

    /// The key a test's list is named by; the timeout tests name their own.
    fn test_key() -> crate::config::HookListKey {
        crate::config::HookListKey::new("before.hooks")
    }

    fn test_entry_key() -> EntryKey<'static> {
        static KEY: std::sync::OnceLock<crate::config::HookListKey> = std::sync::OnceLock::new();
        EntryKey {
            list: KEY.get_or_init(|| crate::config::HookListKey::new("before_publish.hooks")),
            index: 0,
        }
    }

    fn test_logger() -> StageLogger {
        StageLogger::new("test", Verbosity::Normal)
    }

    fn vars_with_snapshot(is_snapshot: bool) -> TemplateVars {
        let mut v = TemplateVars::new();
        v.set("IsSnapshot", if is_snapshot { "true" } else { "false" });
        v
    }

    fn structured(cmd: &str, if_cond: Option<&str>) -> HookEntry {
        HookEntry::Structured(StructuredHook {
            cmd: cmd.to_string(),
            if_condition: if_cond.map(str::to_string),
            ..Default::default()
        })
    }

    #[test]
    fn hook_if_snapshot_template_runs_on_snapshot() {
        let log = test_logger();
        let vars = vars_with_snapshot(true);
        let hooks = vec![structured(
            &HookShell::on_this_host().succeed(""),
            Some("{{ IsSnapshot }}"),
        )];
        // dry_run=true → no actual exec; the function still evaluates the gate.
        run_hooks(
            &hooks,
            "test",
            &test_key(),
            HookRunContext::new(true, &log, Some(&vars)),
        )
        .expect("snapshot=true must let the hook proceed");
    }

    #[test]
    fn hook_if_snapshot_template_skips_when_not_snapshot() {
        let log = test_logger();
        let vars = vars_with_snapshot(false);
        let hooks = vec![structured(
            "false-cmd-must-be-skipped",
            Some("{{ IsSnapshot }}"),
        )];
        run_hooks(
            &hooks,
            "test",
            &test_key(),
            HookRunContext::new(false, &log, Some(&vars)),
        )
        .expect("falsy `if:` must skip without spawning the cmd");
    }

    #[test]
    fn hook_if_literal_true_always_runs() {
        let log = test_logger();
        let vars = vars_with_snapshot(false);
        let hooks = vec![structured(
            &HookShell::on_this_host().succeed(""),
            Some("true"),
        )];
        run_hooks(
            &hooks,
            "test",
            &test_key(),
            HookRunContext::new(true, &log, Some(&vars)),
        )
        .expect("`if: true` must proceed");
    }

    #[test]
    fn hook_if_empty_literal_is_noop_gate() {
        let log = test_logger();
        let vars = vars_with_snapshot(false);
        let hooks = vec![structured(&HookShell::on_this_host().succeed(""), Some(""))];
        run_hooks(
            &hooks,
            "test",
            &test_key(),
            HookRunContext::new(true, &log, Some(&vars)),
        )
        .expect("empty `if:` literal must be a no-op (always proceed)");
    }

    #[test]
    fn hook_if_empty_literal_no_vars_proceeds() {
        // The no-`template_vars` branch must treat an empty `if:` as
        // "no gate set" → proceed, identical to the template path and to
        // `evaluate_if_condition`'s `Some("")` contract. A dry-run hook that
        // would loudly fail if executed proves the gate let it through (the
        // command is logged, never spawned, under dry-run).
        let log = test_logger();
        let hooks = vec![structured(&HookShell::on_this_host().succeed(""), Some(""))];
        run_hooks(
            &hooks,
            "test",
            &test_key(),
            HookRunContext::new(true, &log, None),
        )
        .expect("empty `if:` with no vars must proceed (no-op gate)");
    }

    #[test]
    fn hook_if_blank_literal_no_vars_proceeds() {
        // A blank `if:` imposes no gate either — `active_if_gate` folds it
        // the way it folds the empty one, so one added space cannot flip a
        // hook from "always run" to "never run".
        let log = test_logger();
        let hooks = vec![structured(
            &HookShell::on_this_host().succeed(""),
            Some("  "),
        )];
        run_hooks(
            &hooks,
            "test",
            &test_key(),
            HookRunContext::new(true, &log, None),
        )
        .expect("blank `if:` with no vars must proceed (no-op gate)");
    }

    #[test]
    fn hook_if_falsy_literal_no_vars_skips() {
        // The complementary test: an explicitly-falsy literal still skips on
        // the no-vars path. `false-cmd` would error if spawned; a non-dry-run
        // call succeeding proves it was skipped, not executed.
        let log = test_logger();
        // A blank literal sets no gate, so only the non-empty spellings of
        // the documented falsy set apply here.
        use crate::test_helpers::bool_spellings::{DocumentedOutcome, documented_bool_row};
        let row = documented_bool_row("`if:` (and a hook's `if:`)");
        assert!(!row.falsy.is_empty(), "{row:?}");
        for falsy in row.falsy.iter().filter(|v| !v.trim().is_empty()) {
            let hooks = vec![structured(
                "false-cmd-must-be-skipped",
                Some(falsy.as_str()),
            )];
            run_hooks(
                &hooks,
                "test",
                &test_key(),
                HookRunContext::new(false, &log, None),
            )
            .expect("falsy literal `if:` with no vars must skip without spawning");
        }
        // A gate the row says reads as true runs the hook, whose missing
        // command then fails the run.
        for (value, outcome) in [("auto", row.auto), ("anything", row.other)] {
            assert_eq!(outcome, DocumentedOutcome::True, "{value:?}");
            let hooks = vec![structured("false-cmd-must-be-skipped", Some(value))];
            assert!(
                run_hooks(
                    &hooks,
                    "test",
                    &test_key(),
                    HookRunContext::new(false, &log, None)
                )
                .is_err(),
                "`if: {value}` must run the hook"
            );
        }
    }

    /// Run a single real (non-dry-run) hook that appends `KEY=$KEY` lines to
    /// `out_file` for each requested key, so the caller can assert what the
    /// hook actually saw in its process environment.
    fn run_env_probe_hook(
        out_file: &std::path::Path,
        keys: &[&str],
        hook_env: Option<Vec<String>>,
        build_env: Option<&HashMap<String, String>>,
    ) -> Result<()> {
        let log = test_logger();
        let shell = HookShell::on_this_host();
        let probe = keys
            .iter()
            .map(|k| shell.append_line(&format!("{k}={}", shell.var(k)), out_file))
            .collect::<Vec<_>>()
            .join("\n");
        let hooks = vec![HookEntry::Structured(StructuredHook {
            cmd: probe,
            env: hook_env,
            ..Default::default()
        })];
        let vars = TemplateVars::new();
        run_hooks(
            &hooks,
            "build",
            &test_key(),
            HookRunContext {
                dry_run: false,
                log: &log,
                template_vars: Some(&vars),
                build_env,
                extra_env: None,
            },
        )
    }

    /// A hook `env:` entry reads the entry above it, and `cmd:` and `dir:`
    /// read the hook's own env.
    #[test]
    fn hook_env_entries_chain_and_cmd_and_dir_read_them() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("work");
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("chain.txt");
        let log = test_logger();
        let hooks = vec![HookEntry::Structured(StructuredHook {
            cmd: HookShell::on_this_host().write_line("{{ .Env.C }}", &out),
            dir: Some("{{ .Env.WORK }}".to_string()),
            env: Some(vec![
                format!("WORK={}", dir.display().to_string().replace('\\', "/")),
                "A=value".to_string(),
                "B={{ .Env.A }}-b".to_string(),
                "C={{ .Env.B }}-c".to_string(),
            ]),
            ..Default::default()
        })];
        let vars = TemplateVars::new();
        run_hooks(
            &hooks,
            "build",
            &test_key(),
            HookRunContext {
                dry_run: false,
                log: &log,
                template_vars: Some(&vars),
                build_env: None,
                extra_env: None,
            },
        )
        .expect("hook must run");
        let contents = std::fs::read_to_string(&out).unwrap();
        assert_eq!(contents.trim(), "value-b-c");
    }

    /// The `if:` gate is evaluated before the hook's own `env:` is rendered,
    /// so a gate reading one of those entries sees it unset and skips the
    /// hook, and a skipped hook's unrenderable env never fails the run.
    #[test]
    fn the_if_gate_does_not_read_the_hooks_own_env() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("ran.txt");
        let log = test_logger();
        let vars = TemplateVars::new();
        let run = |if_condition: &str, env: Vec<String>| {
            let hooks = vec![HookEntry::Structured(StructuredHook {
                cmd: format!(
                    "echo ran > {}",
                    marker.display().to_string().replace('\\', "/")
                ),
                env: Some(env),
                if_condition: Some(if_condition.to_string()),
                ..Default::default()
            })];
            run_hooks(
                &hooks,
                "build",
                &test_key(),
                HookRunContext {
                    dry_run: false,
                    log: &log,
                    template_vars: Some(&vars),
                    build_env: None,
                    extra_env: None,
                },
            )
        };
        run(
            "{{ .Env.ONLY_IN_HOOK }}",
            vec!["ONLY_IN_HOOK=true".to_string()],
        )
        .expect("an unset gate variable renders empty and skips the hook");
        assert!(!marker.exists(), "the gate must not see the hook's own env");
        run("false", vec!["X={{ .Env.UNDEFINED_ANYWHERE }}".to_string()])
            .expect("a skipped hook's env is never rendered");
        assert!(!marker.exists());
    }

    #[test]
    fn build_env_reaches_build_hook() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let out = dir.join("reaches.txt");
        let _ = std::fs::remove_file(&out);

        let mut build_env = HashMap::new();
        build_env.insert("MY_BUILD_VAR".to_string(), "from-build-env".to_string());

        run_env_probe_hook(&out, &["MY_BUILD_VAR"], None, Some(&build_env)).expect("hook must run");

        let contents = std::fs::read_to_string(&out).unwrap();
        assert!(
            contents.contains("MY_BUILD_VAR=from-build-env"),
            "build env var must reach the hook; got: {contents:?}"
        );
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn hook_env_overrides_build_env_on_key_conflict() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let out = dir.join("precedence.txt");
        let _ = std::fs::remove_file(&out);

        let mut build_env = HashMap::new();
        build_env.insert("SHARED".to_string(), "build-loses".to_string());

        run_env_probe_hook(
            &out,
            &["SHARED"],
            Some(vec!["SHARED=hook-wins".to_string()]),
            Some(&build_env),
        )
        .expect("hook must run");

        let contents = std::fs::read_to_string(&out).unwrap();
        assert!(
            contents.contains("SHARED=hook-wins"),
            "hook env must override build env on key conflict (GR append order); got: {contents:?}"
        );
        assert!(
            !contents.contains("SHARED=build-loses"),
            "build env value must not survive a hook-env override; got: {contents:?}"
        );
        let _ = std::fs::remove_file(&out);
    }

    /// Like [`run_env_probe_hook`] but exercises the `extra_env` channel.
    fn run_extra_env_probe_hook(
        out_file: &std::path::Path,
        keys: &[&str],
        hook_env: Option<Vec<String>>,
        extra_env: &[(String, String)],
    ) -> Result<()> {
        let log = test_logger();
        let shell = HookShell::on_this_host();
        let probe = keys
            .iter()
            .map(|k| shell.append_line(&format!("{k}={}", shell.var(k)), out_file))
            .collect::<Vec<_>>()
            .join("\n");
        let hooks = vec![HookEntry::Structured(StructuredHook {
            cmd: probe,
            env: hook_env,
            ..Default::default()
        })];
        let vars = TemplateVars::new();
        run_hooks(
            &hooks,
            "test",
            &test_key(),
            HookRunContext::new(false, &log, Some(&vars)).with_extra_env(extra_env),
        )
    }

    #[test]
    fn extra_env_reaches_hook() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let out = dir.join("reaches.txt");
        let _ = std::fs::remove_file(&out);

        let extra = vec![("MY_EXTRA_VAR".to_string(), "from-extra-env".to_string())];
        run_extra_env_probe_hook(&out, &["MY_EXTRA_VAR"], None, &extra).expect("hook must run");

        let contents = std::fs::read_to_string(&out).unwrap();
        assert!(
            contents.contains("MY_EXTRA_VAR=from-extra-env"),
            "extra env var must reach the hook; got: {contents:?}"
        );
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn hook_env_overrides_extra_env_on_key_conflict() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let out = dir.join("precedence.txt");
        let _ = std::fs::remove_file(&out);

        let extra = vec![("SHARED".to_string(), "extra-loses".to_string())];
        run_extra_env_probe_hook(
            &out,
            &["SHARED"],
            Some(vec!["SHARED=hook-wins".to_string()]),
            &extra,
        )
        .expect("hook must run");

        let contents = std::fs::read_to_string(&out).unwrap();
        assert!(
            contents.contains("SHARED=hook-wins"),
            "hook env must override extra env on key conflict; got: {contents:?}"
        );
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn absent_build_env_is_unchanged_behavior() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let out = dir.join("absent.txt");
        let _ = std::fs::remove_file(&out);

        // No build env at all, and the probed key is unset → empty value, no panic.
        run_env_probe_hook(&out, &["NOT_SET_ANYWHERE"], None, None).expect("hook must run");

        let contents = std::fs::read_to_string(&out).unwrap();
        assert!(
            contents.contains("NOT_SET_ANYWHERE="),
            "absent build env must leave behavior unchanged; got: {contents:?}"
        );
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn empty_build_env_map_adds_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let out = dir.join("empty.txt");
        let _ = std::fs::remove_file(&out);

        let build_env: HashMap<String, String> = HashMap::new();
        run_env_probe_hook(&out, &["NOT_SET_ANYWHERE"], None, Some(&build_env))
            .expect("hook must run");

        let contents = std::fs::read_to_string(&out).unwrap();
        assert!(
            contents.contains("NOT_SET_ANYWHERE="),
            "empty build env map must be a no-op; got: {contents:?}"
        );
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn hook_if_render_error_propagates() {
        let log = test_logger();
        let vars = vars_with_snapshot(false);
        let hooks = vec![structured(
            &HookShell::on_this_host().succeed(""),
            Some("{{ UndefinedSymbol }}"),
        )];
        let err = run_hooks(
            &hooks,
            "test",
            &test_key(),
            HookRunContext::new(true, &log, Some(&vars)),
        )
        .expect_err("unrenderable template must return Err");
        let chain = format!("{err:#}");
        assert!(
            chain.contains("template render failed") || chain.contains("UndefinedSymbol"),
            "expected render-error diagnostic, got: {chain}",
        );
    }

    /// A secret the hook's own `env:` carries and its `cmd:` interpolates.
    const HOOK_SECRET: &str = "ghp_realsecretvalue";

    /// A structured hook whose `env:` exports `DEPLOY_TOKEN` and whose `cmd:`
    /// interpolates it, so the rendered command line carries the value.
    #[cfg(feature = "test-helpers")]
    fn secret_hook(cmd: &str) -> HookEntry {
        HookEntry::Structured(StructuredHook {
            cmd: cmd.to_string(),
            env: Some(vec![format!("DEPLOY_TOKEN={HOOK_SECRET}")]),
            ..Default::default()
        })
    }

    /// The `[hook output]` summary is the only default-verbosity line that
    /// carries the child's own bytes, so a secret that exists solely in the
    /// hook's `env:` reaches an operator's terminal through it.
    #[cfg(feature = "test-helpers")]
    #[test]
    fn hook_output_line_redacts_a_secret_from_the_hook_env() {
        let (log, cap) = StageLogger::with_capture("test", Verbosity::Normal);
        let shell = HookShell::on_this_host();
        let hooks = vec![HookEntry::Structured(StructuredHook {
            cmd: shell.print(&shell.var("DEPLOY_TOKEN")),
            env: Some(vec![format!("DEPLOY_TOKEN={HOOK_SECRET}")]),
            output: Some(true),
            ..Default::default()
        })];
        run_hooks(
            &hooks,
            "test",
            &test_key(),
            HookRunContext::new(false, &log, None),
        )
        .expect("hook must run");
        let summary = cap
            .all_messages()
            .into_iter()
            .map(|(_, m)| m)
            .find(|m| m.contains("[hook output]"))
            .expect("the run must emit one hook output summary");
        assert!(
            summary.contains("$DEPLOY_TOKEN"),
            "the summary must name the masked variable; got: {summary:?}"
        );
        assert!(
            !summary.contains(HOOK_SECRET),
            "the summary must not carry the secret value; got: {summary:?}"
        );
    }

    #[cfg(feature = "test-helpers")]
    #[test]
    fn dry_run_hook_line_redacts_a_secret_from_the_hook_env() {
        let (log, cap) = StageLogger::with_capture("test", Verbosity::Normal);
        let hooks = vec![secret_hook(
            "curl -H 'Authorization: {{ .Env.DEPLOY_TOKEN }}'",
        )];
        let mut vars = TemplateVars::new();
        vars.set_env("DEPLOY_TOKEN", HOOK_SECRET);
        run_hooks(
            &hooks,
            "test",
            &test_key(),
            HookRunContext::new(true, &log, Some(&vars)),
        )
        .expect("dry-run must not execute the hook");
        let lines = cap
            .all_messages()
            .into_iter()
            .map(|(_, m)| m)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            lines.contains("$DEPLOY_TOKEN"),
            "the dry-run line must name the masked variable; got: {lines:?}"
        );
        assert!(
            !lines.contains(HOOK_SECRET),
            "the dry-run line must not carry the secret value; got: {lines:?}"
        );
    }

    #[cfg(feature = "test-helpers")]
    #[test]
    fn verbose_hook_line_redacts_a_secret_from_the_hook_env() {
        let (log, cap) = StageLogger::with_capture("test", Verbosity::Verbose);
        let shell = HookShell::on_this_host();
        let hooks = vec![secret_hook(&shell.succeed("{{ .Env.DEPLOY_TOKEN }}"))];
        let mut vars = TemplateVars::new();
        vars.set_env("DEPLOY_TOKEN", HOOK_SECRET);
        run_hooks(
            &hooks,
            "test",
            &test_key(),
            HookRunContext::new(false, &log, Some(&vars)),
        )
        .expect("hook must run");
        let messages: Vec<String> = cap.all_messages().into_iter().map(|(_, m)| m).collect();
        for msg in &messages {
            assert!(
                !msg.contains(HOOK_SECRET),
                "no logged line may carry the secret value; got: {msg:?}"
            );
        }
        // A negative alone passes when the hook never ran, or when the line
        // that should carry the masked command was never emitted at all.
        assert!(
            messages
                .iter()
                .any(|m| m.contains("$DEPLOY_TOKEN") && m.contains(&shell.succeed(""))),
            "the verbose line must show the command with the value masked; got: {messages:?}"
        );
    }

    #[cfg(feature = "test-helpers")]
    #[test]
    fn hook_result_line_redacts_the_rendered_command() {
        let (log, cap) = StageLogger::with_capture("test", Verbosity::Normal);
        let shell = HookShell::on_this_host();
        let hooks = vec![secret_hook(&shell.succeed("{{ .Env.DEPLOY_TOKEN }}"))];
        let mut vars = TemplateVars::new();
        vars.set_env("DEPLOY_TOKEN", HOOK_SECRET);
        run_hooks(
            &hooks,
            "test",
            &test_key(),
            HookRunContext::new(false, &log, Some(&vars)),
        )
        .expect("hook must run");
        let result_line = cap
            .all_messages()
            .into_iter()
            .find(|(_, m)| m.starts_with("ran test hook: "))
            .map(|(_, m)| m)
            .expect("the run must emit one result line");
        assert!(
            result_line.contains("$DEPLOY_TOKEN") && !result_line.contains(HOOK_SECRET),
            "the result line summarises the masked command; got: {result_line:?}"
        );
    }

    #[test]
    fn hook_failure_context_redacts_the_rendered_command() {
        let log = test_logger();
        let hooks = vec![secret_hook_failing()];
        let mut vars = TemplateVars::new();
        vars.set_env("DEPLOY_TOKEN", HOOK_SECRET);
        let err = run_hooks(
            &hooks,
            "test",
            &test_key(),
            HookRunContext::new(false, &log, Some(&vars)),
        )
        .expect_err("a non-zero hook must fail the run");
        let chain = format!("{err:#}");
        assert!(
            chain.contains("$DEPLOY_TOKEN"),
            "the error chain must name the masked variable; got: {chain}"
        );
        assert!(
            !chain.contains(HOOK_SECRET),
            "the error chain must not carry the secret value; got: {chain}"
        );
    }

    /// The [`secret_hook`] shape with a non-zero exit, for the failure-path
    /// assertion (available without the capture feature).
    fn secret_hook_failing() -> HookEntry {
        HookEntry::Structured(StructuredHook {
            cmd: HookShell::on_this_host().fail("{{ .Env.DEPLOY_TOKEN }}"),
            env: Some(vec![format!("DEPLOY_TOKEN={HOOK_SECRET}")]),
            ..Default::default()
        })
    }

    #[cfg(feature = "test-helpers")]
    #[test]
    fn hook_effective_env_masks_a_build_env_secret() {
        // The secret arrives through the build env, not the hook's own `env:`,
        // so a logger carrying only the process env would print it.
        let (log, cap) = StageLogger::with_capture("test", Verbosity::Normal);
        let hooks = vec![HookEntry::Structured(StructuredHook {
            cmd: HookShell::on_this_host().succeed("{{ .Env.BUILD_TOKEN }}"),
            ..Default::default()
        })];
        let mut vars = TemplateVars::new();
        vars.set_env("BUILD_TOKEN", "ghp_buildenvsecret");
        let mut build_env = HashMap::new();
        build_env.insert("BUILD_TOKEN".to_string(), "ghp_buildenvsecret".to_string());
        run_hooks(
            &hooks,
            "test",
            &test_key(),
            HookRunContext {
                dry_run: true,
                log: &log,
                template_vars: Some(&vars),
                build_env: Some(&build_env),
                extra_env: None,
            },
        )
        .expect("dry-run must not execute the hook");
        let lines = cap
            .all_messages()
            .into_iter()
            .map(|(_, m)| m)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            lines.contains("$BUILD_TOKEN") && !lines.contains("ghp_buildenvsecret"),
            "a build-env secret must be masked in the hook line too; got: {lines:?}"
        );
    }

    #[test]
    fn hook_executes_the_unredacted_command() {
        // Redaction is a logging concern: the argv handed to `sh -c` keeps the
        // real value, or the hook cannot do its job.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let out = dir.join("executed.txt");
        let _ = std::fs::remove_file(&out);

        let log = test_logger();
        let hooks = vec![HookEntry::Structured(StructuredHook {
            // Written as a literal, so a masked `$DEPLOY_TOKEN` would end up
            // in the file as written instead of being expanded by the shell
            // from the hook's own env.
            cmd: HookShell::on_this_host().write_literal("{{ .Env.DEPLOY_TOKEN }}", &out),
            env: Some(vec![format!("DEPLOY_TOKEN={HOOK_SECRET}")]),
            ..Default::default()
        })];
        let mut vars = TemplateVars::new();
        vars.set_env("DEPLOY_TOKEN", HOOK_SECRET);
        run_hooks(
            &hooks,
            "test",
            &test_key(),
            HookRunContext::new(false, &log, Some(&vars)),
        )
        .expect("hook must run");

        let contents = std::fs::read_to_string(&out).unwrap();
        assert!(
            contents.contains(HOOK_SECRET),
            "the executed command must carry the real value, not the mask; got: {contents:?}"
        );
        let _ = std::fs::remove_file(&out);
    }

    #[cfg(feature = "test-helpers")]
    #[test]
    fn hook_output_summary_suppressed_at_verbose() {
        // With `output: true` the run helper tees the hook's stdout live at
        // verbose, so the `[hook output]` status summary must NOT also fire —
        // otherwise the same line prints twice. The capture records the status
        // lines; none may carry the `[hook output]` prefix at verbose.
        let (log, cap) = StageLogger::with_capture("test", Verbosity::Verbose);
        let hooks = vec![HookEntry::Structured(StructuredHook {
            cmd: "echo HOOKSTDOUTLINE".to_string(),
            output: Some(true),
            ..Default::default()
        })];
        let vars = TemplateVars::new();
        run_hooks(
            &hooks,
            "test",
            &test_key(),
            HookRunContext::new(false, &log, Some(&vars)),
        )
        .expect("hook must run");
        let summarized = cap
            .all_messages()
            .into_iter()
            .any(|(_, m)| m.contains("[hook output]"));
        assert!(
            !summarized,
            "at verbose the live tee owns the hook stdout; the [hook output] \
             summary must be suppressed to avoid a double print"
        );
    }

    #[cfg(feature = "test-helpers")]
    #[test]
    fn hook_output_summary_present_at_normal() {
        // The complementary test: at non-verbose verbosity the live stream is
        // suppressed, so the `[hook output]` summary IS the only output for
        // the hook's stdout and must still fire.
        let (log, cap) = StageLogger::with_capture("test", Verbosity::Normal);
        let hooks = vec![HookEntry::Structured(StructuredHook {
            cmd: "echo HOOKSTDOUTLINE".to_string(),
            output: Some(true),
            ..Default::default()
        })];
        let vars = TemplateVars::new();
        run_hooks(
            &hooks,
            "test",
            &test_key(),
            HookRunContext::new(false, &log, Some(&vars)),
        )
        .expect("hook must run");
        let summarized = cap
            .all_messages()
            .into_iter()
            .any(|(_, m)| m.contains("[hook output]") && m.contains("HOOKSTDOUTLINE"));
        assert!(
            summarized,
            "at normal verbosity the [hook output] summary must carry the hook's stdout"
        );
    }

    #[test]
    fn a_hook_past_its_timeout_is_ended_and_names_its_key() {
        if !crate::run::ToolLimit::bounds_a_terminal_prompt() {
            eprintln!(
                "skipped: anodizer holds the terminal foreground, where a hook runs unlimited"
            );
            return;
        }
        let dir = crate::test_helpers::fake_tool::FakeToolDir::new();
        dir.tool("slow-hook").sleeps(30).install();
        let hooks = vec![HookEntry::Structured(StructuredHook {
            cmd: dir.tool_path("slow-hook").display().to_string(),
            timeout: Some(crate::config::HumanDuration(
                std::time::Duration::from_millis(300),
            )),
            ..Default::default()
        })];
        let log = test_logger();
        let started = std::time::Instant::now();
        let err = run_hooks(
            &hooks,
            "before",
            &test_key(),
            HookRunContext::new(false, &log, None),
        )
        .expect_err("the hook outlives its limit");
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
        let text = format!("{err:#}");
        assert!(
            text.contains(
                "running the hook did not finish within 300ms and was killed; raise before.hooks[0].timeout if it needs longer"
            ),
            "{text}"
        );
        assert!(crate::run::is_tool_timeout(&err), "{text}");
    }

    /// A hook that fails prints one line naming the hook, its shell, its exit
    /// and its stderr, with nothing the time limit added in front.
    #[test]
    fn a_failing_hook_fails_with_one_line_naming_the_hook_and_its_exit() {
        let cmd = HookShell::on_this_host().fail("");
        let hooks = vec![HookEntry::Simple(cmd.clone())];
        let log = test_logger();
        let err = run_hooks(
            &hooks,
            "before",
            &test_key(),
            HookRunContext::new(false, &log, None),
        )
        .expect_err("the hook fails");
        let shell = crate::tool_detect::shell_command(&cmd, None)
            .expect("the shell command is built")
            .shell();
        assert_eq!(
            format!("{err:#}"),
            format!(
                "before hook (through {shell}): {cmd} failed with exit code: 1; stderr: <no stderr>"
            )
        );
        assert!(!crate::run::is_tool_timeout(&err));
    }

    #[test]
    fn a_hook_without_a_timeout_takes_thirty_minutes_and_a_zero_one_is_refused() {
        assert_eq!(
            crate::config::StructuredHook::DEFAULT_TIMEOUT,
            std::time::Duration::from_secs(30 * 60)
        );
        let hook: StructuredHook = serde_yaml_ng::from_str("cmd: make\ntimeout: 1h\n").unwrap();
        assert_eq!(
            hook.timeout.map(|t| t.0),
            Some(std::time::Duration::from_secs(3600))
        );
        let err = serde_yaml_ng::from_str::<StructuredHook>("cmd: make\ntimeout: 0s\n")
            .expect_err("a zero limit is refused");
        assert!(err.to_string().contains("timeout"), "{err}");
    }

    // per-crate before_publish

    use crate::artifact::{Artifact, ArtifactKind};
    use crate::config::{Config, CrateConfig, HooksConfig};
    use crate::context::{Context, ContextOptions};

    /// A crate config carrying a per-crate `before_publish` hook that writes
    /// the rendered `{{ .Version }}` and each `{{ .ArtifactName }}` it sees to
    /// `out_file` — so a test can assert which version-scope and which
    /// artifacts the hook observed.
    fn crate_with_before_publish(name: &str, out_file: &str) -> CrateConfig {
        let probe = format!("echo {name}:{{{{ .Version }}}}:{{{{ .ArtifactName }}}} >> {out_file}");
        CrateConfig {
            name: name.to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            before_publish: Some(HooksConfig {
                from_post: false,
                hooks: Some(vec![HookEntry::Simple(probe)]),
                post: None,
            }),
            ..Default::default()
        }
    }

    fn pkg_artifact(crate_name: &str, file_name: &str) -> Artifact {
        Artifact {
            kind: ArtifactKind::LinuxPackage,
            path: std::path::PathBuf::from(file_name),
            name: file_name.to_string(),
            target: None,
            crate_name: crate_name.to_string(),
            metadata: HashMap::new(),
            size: None,
        }
    }

    /// Fixed-tag resolver: each crate gets a distinct version so the test can
    /// prove the per-crate scope re-anchors `Version` per crate.
    fn fixed_tag(_ctx: &Context, c: &CrateConfig) -> Option<String> {
        match c.name.as_str() {
            "foo" => Some("v1.2.3".to_string()),
            "bar" => Some("v9.9.9".to_string()),
            _ => Some("v0.0.0".to_string()),
        }
    }

    /// Per-crate `before_publish` fires once per crate, scoped to that crate's
    /// own `Version` and restricted to that crate's artifacts. The global
    /// `before_publish` (absent here) does not fire.
    #[test]
    fn per_crate_before_publish_scopes_version_and_artifacts() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let out = dir.join("scoped.txt");
        let _ = std::fs::remove_file(&out);
        let out_s = out.display().to_string().replace('\\', "/");

        let config = Config {
            crates: vec![
                crate_with_before_publish("foo", &out_s),
                crate_with_before_publish("bar", &out_s),
            ],
            ..Default::default()
        };
        let mut ctx = Context::new(config, ContextOptions::default());
        ctx.artifacts.add(pkg_artifact("foo", "foo_1.2.3.deb"));
        ctx.artifacts.add(pkg_artifact("bar", "bar_9.9.9.deb"));

        let log = ctx.logger("before-publish");
        run_per_crate_before_publish_with_resolver(&mut ctx, false, &log, &fixed_tag)
            .expect("per-crate before_publish must run");

        let contents = std::fs::read_to_string(&out).unwrap();
        // foo's hook ran with foo's version, seeing only foo's artifact.
        assert!(
            contents.contains("foo:1.2.3:foo_1.2.3.deb"),
            "foo hook must be scoped to foo's version + artifact; got: {contents:?}"
        );
        // bar's hook ran with bar's version, seeing only bar's artifact.
        assert!(
            contents.contains("bar:9.9.9:bar_9.9.9.deb"),
            "bar hook must be scoped to bar's version + artifact; got: {contents:?}"
        );
        // No cross-contamination: foo's hook never saw bar's artifact.
        assert!(
            !contents.contains("foo:1.2.3:bar_9.9.9.deb"),
            "foo hook must NOT see bar's artifact; got: {contents:?}"
        );
        assert!(
            !contents.contains("bar:9.9.9:foo_1.2.3.deb"),
            "bar hook must NOT see foo's artifact; got: {contents:?}"
        );
        let _ = std::fs::remove_file(&out);
    }

    /// With a non-empty `selected_crates`, only the selected crate's per-crate
    /// `before_publish` fires — the publish-only per-crate loop sets a single
    /// selected crate, so a sibling's hooks must not leak into that iteration.
    #[test]
    fn per_crate_before_publish_honors_selected_crates() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let out = dir.join("selected.txt");
        let _ = std::fs::remove_file(&out);
        let out_s = out.display().to_string().replace('\\', "/");

        let config = Config {
            crates: vec![
                crate_with_before_publish("foo", &out_s),
                crate_with_before_publish("bar", &out_s),
            ],
            ..Default::default()
        };
        let opts = ContextOptions {
            selected_crates: vec!["foo".to_string()],
            ..Default::default()
        };
        let mut ctx = Context::new(config, opts);
        ctx.artifacts.add(pkg_artifact("foo", "foo_1.2.3.deb"));
        ctx.artifacts.add(pkg_artifact("bar", "bar_9.9.9.deb"));

        let log = ctx.logger("before-publish");
        run_per_crate_before_publish_with_resolver(&mut ctx, false, &log, &fixed_tag)
            .expect("selected per-crate before_publish must run");

        let contents = std::fs::read_to_string(&out).unwrap();
        assert!(
            contents.contains("foo:1.2.3:foo_1.2.3.deb"),
            "selected crate foo's hook must fire; got: {contents:?}"
        );
        assert!(
            !contents.contains("bar:"),
            "unselected crate bar's hook must NOT fire; got: {contents:?}"
        );
        let _ = std::fs::remove_file(&out);
    }

    /// A config with NO per-crate `before_publish` block is a no-op (single
    /// crate / lockstep parity — the global block, if any, still fires
    /// separately in `run`).
    #[test]
    fn per_crate_before_publish_noop_without_block() {
        let config = Config {
            crates: vec![CrateConfig {
                name: "foo".to_string(),
                path: ".".to_string(),
                tag_template: Some("v{{ .Version }}".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut ctx = Context::new(config, ContextOptions::default());
        ctx.artifacts.add(pkg_artifact("foo", "foo.deb"));
        let log = ctx.logger("before-publish");
        // No hooks → must succeed without spawning anything.
        run_per_crate_before_publish_with_resolver(&mut ctx, false, &log, &fixed_tag)
            .expect("absent per-crate before_publish must be a no-op");
    }

    /// Full `BeforePublishStage::run` path (via the resolver-injectable inner)
    /// with an EMPTY `selected_crates`: every configured crate's per-crate
    /// `before_publish` must fire, each scoped to its own version and
    /// artifacts. This is the full-release path — no `--crate` subset, so the
    /// implicit-all selection iterates every crate.
    #[test]
    fn before_publish_stage_empty_selection_fires_every_crate() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let out = dir.join("all.txt");
        let _ = std::fs::remove_file(&out);
        let out_s = out.display().to_string().replace('\\', "/");

        let config = Config {
            crates: vec![
                crate_with_before_publish("foo", &out_s),
                crate_with_before_publish("bar", &out_s),
            ],
            ..Default::default()
        };
        // ContextOptions::default() leaves selected_crates empty → implicit-all.
        let mut ctx = Context::new(config, ContextOptions::default());
        assert!(
            ctx.options.selected_crates.is_empty(),
            "this test exercises the empty-selection (full-release) path"
        );
        ctx.artifacts.add(pkg_artifact("foo", "foo_1.2.3.deb"));
        ctx.artifacts.add(pkg_artifact("bar", "bar_9.9.9.deb"));

        let log = ctx.logger("before-publish");
        before_publish_stage_inner(&mut ctx, false, &log, &fixed_tag)
            .expect("full before-publish stage must run with empty selection");

        let contents = std::fs::read_to_string(&out).unwrap();
        assert!(
            contents.contains("foo:1.2.3:foo_1.2.3.deb"),
            "every crate's before_publish must fire on the full-release path; \
             foo missing in: {contents:?}"
        );
        assert!(
            contents.contains("bar:9.9.9:bar_9.9.9.deb"),
            "every crate's before_publish must fire on the full-release path; \
             bar missing in: {contents:?}"
        );
        let _ = std::fs::remove_file(&out);
    }

    #[cfg(feature = "test-helpers")]
    #[test]
    fn before_publish_entry_emits_one_summary_not_per_artifact() {
        let (log, cap) = StageLogger::with_capture("before-publish", Verbosity::Verbose);
        let artifacts = vec![
            pkg_artifact("foo", "a.deb"),
            pkg_artifact("foo", "b.deb"),
            pkg_artifact("foo", "c.deb"),
        ];
        let base = TemplateVars::new();
        run_before_publish_entry(
            &HookEntry::Simple(HookShell::on_this_host().succeed("")),
            test_entry_key(),
            &artifacts,
            false,
            &log,
            &base,
        )
        .expect("entry must run over every artifact");

        let msgs = cap.all_messages();
        let summary_status: Vec<&String> = msgs
            .iter()
            .filter(|(lvl, m)| {
                *lvl == LogLevel::Status && m.contains("before-publish hook") && m.contains('3')
            })
            .map(|(_, m)| m)
            .collect();
        assert_eq!(
            summary_status.len(),
            1,
            "exactly one default-level summary line for 3 artifacts; got: {:?}",
            msgs
        );
        let ran_status = msgs
            .iter()
            .filter(|(lvl, m)| *lvl == LogLevel::Status && m.starts_with("ran "))
            .count();
        assert_eq!(
            ran_status, 1,
            "no per-artifact 'ran' line may reach default level; got: {msgs:?}"
        );
        let per_artifact_verbose = msgs
            .iter()
            .filter(|(lvl, m)| {
                *lvl == LogLevel::Verbose && m.starts_with("ran ") && m.contains(".deb")
            })
            .count();
        assert_eq!(
            per_artifact_verbose, 3,
            "each artifact's 'ran' detail must be verbose-only and name the artifact; got: {msgs:?}"
        );
    }

    /// The summary counts only artifacts the hook actually ran on, not `if:`-skipped ones.
    #[cfg(feature = "test-helpers")]
    #[test]
    fn before_publish_summary_excludes_if_skipped_artifacts() {
        let (log, cap) = StageLogger::with_capture("before-publish", Verbosity::Verbose);
        let artifacts = vec![
            pkg_artifact("foo", "a.deb"),
            pkg_artifact("foo", "b.deb"),
            pkg_artifact("foo", "c.deb"),
        ];
        let base = TemplateVars::new();
        // Truthy only for `b.deb`; the other two are `if:`-skipped.
        run_before_publish_entry(
            &HookEntry::Structured(StructuredHook {
                cmd: HookShell::on_this_host().succeed(""),
                if_condition: Some("{{ ArtifactName == \"b.deb\" }}".to_string()),
                ..Default::default()
            }),
            test_entry_key(),
            &artifacts,
            false,
            &log,
            &base,
        )
        .expect("entry must run");

        let msgs = cap.all_messages();
        let summary: Vec<&String> = msgs
            .iter()
            .filter(|(lvl, m)| *lvl == LogLevel::Status && m.contains("before-publish hook"))
            .map(|(_, m)| m)
            .collect();
        assert_eq!(
            summary.len(),
            1,
            "exactly one default-level summary; got: {msgs:?}"
        );
        assert!(
            summary[0].contains("over 1 artifact") && !summary[0].contains("over 1 artifacts"),
            "summary must count only the one executed artifact (singular), not the 3 filtered-in; \
             got: {:?}",
            summary[0]
        );
        let per_artifact_verbose: Vec<&String> = msgs
            .iter()
            .filter(|(lvl, m)| {
                *lvl == LogLevel::Verbose && m.starts_with("ran ") && m.contains(".deb")
            })
            .map(|(_, m)| m)
            .collect();
        assert_eq!(
            per_artifact_verbose.len(),
            1,
            "only the executed artifact emits a verbose 'ran ... on <name>' line; got: {msgs:?}"
        );
        assert!(
            per_artifact_verbose[0].contains("b.deb"),
            "the one verbose line must name the artifact that actually ran; got: {:?}",
            per_artifact_verbose[0]
        );
    }

    /// `run_once: true` executes the command exactly once regardless of how many artifacts match.
    #[test]
    fn before_publish_run_once_executes_a_single_time_for_many_artifacts() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let out = dir.join("runs.txt");
        let _ = std::fs::remove_file(&out);

        let log = test_logger();
        let artifacts = vec![
            pkg_artifact("foo", "a.deb"),
            pkg_artifact("foo", "b.deb"),
            pkg_artifact("foo", "c.deb"),
        ];
        let mut base = TemplateVars::new();
        base.set("Version", "1.2.3");
        run_before_publish_entry(
            &HookEntry::Structured(StructuredHook {
                cmd: HookShell::on_this_host().append_line("once:{{ .Version }}", &out),
                run_once: true,
                ..Default::default()
            }),
            test_entry_key(),
            &artifacts,
            false,
            &log,
            &base,
        )
        .expect("run_once entry must execute");

        let contents = std::fs::read_to_string(&out).unwrap();
        let lines: Vec<&str> = contents.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(
            lines.len(),
            1,
            "run_once hook must fire exactly once for 3 artifacts; got: {contents:?}"
        );
        assert_eq!(
            lines[0], "once:1.2.3",
            "run_once hook must render run-level vars (Version), not per-artifact vars; got: {contents:?}"
        );
        let _ = std::fs::remove_file(&out);
    }

    /// The run-once `before_publish` path must emit exactly ONE default-level
    /// RESULT line and must NOT echo the joined bash command at `status` — the
    /// command echo belongs at verbose. Regression guard for the double-print +
    /// argv-at-default-verbosity bug.
    #[test]
    fn before_publish_run_once_logs_result_once_no_argv_at_status() {
        let (log, cap) = StageLogger::with_capture("before-publish", Verbosity::Verbose);
        let artifacts = vec![pkg_artifact("foo", "a.deb"), pkg_artifact("foo", "b.deb")];
        let base = TemplateVars::new();
        // A long joined command so an un-summarized argv echo at status is
        // detectable: the trailing sentinel sits past the 80-char summary cut,
        // so it appears ONLY if the full joined command leaks to a status line.
        let shell = HookShell::on_this_host();
        let noop = shell.succeed("");
        let joined = format!(
            "{noop} {}&& echo TAILSENTINEL",
            format!("&& {noop} ").repeat(12)
        );
        run_before_publish_entry(
            &HookEntry::Structured(StructuredHook {
                cmd: joined.clone(),
                run_once: true,
                ..Default::default()
            }),
            test_entry_key(),
            &artifacts,
            false,
            &log,
            &base,
        )
        .expect("run_once entry must execute");

        let msgs = cap.all_messages();
        let status_hook_lines: Vec<&String> = msgs
            .iter()
            .filter(|(lvl, m)| *lvl == LogLevel::Status && m.contains("before-publish hook"))
            .map(|(_, m)| m)
            .collect();
        assert_eq!(
            status_hook_lines.len(),
            1,
            "run-once must emit exactly one default RESULT line (no double-print); got: {msgs:?}"
        );
        assert!(
            status_hook_lines[0].contains("(once)"),
            "the single default line must be the run-once summary; got: {:?}",
            status_hook_lines[0]
        );
        assert!(
            !msgs
                .iter()
                .any(|(lvl, m)| *lvl == LogLevel::Status && m.contains("TAILSENTINEL")),
            "the full joined bash command must NOT be echoed at default verbosity \
             (the summary is truncated); got: {msgs:?}"
        );
        assert!(
            msgs.iter().any(|(lvl, m)| *lvl == LogLevel::Verbose
                && m.contains("ran before-publish hook")
                && m.contains("once")),
            "the per-hook command echo must be demoted to verbose; got: {msgs:?}"
        );
    }

    /// A `run_once` hook whose command exits non-zero must abort the stage
    /// (return `Err`), exactly like a per-artifact hook failure — so a failing
    /// integrity gate still blocks the publish.
    #[test]
    fn before_publish_run_once_nonzero_exit_fails_stage() {
        let log = test_logger();
        let artifacts = vec![pkg_artifact("foo", "a.deb"), pkg_artifact("foo", "b.deb")];
        let base = TemplateVars::new();
        let err = run_before_publish_entry(
            &HookEntry::Structured(StructuredHook {
                cmd: "exit 1".to_string(),
                run_once: true,
                ..Default::default()
            }),
            test_entry_key(),
            &artifacts,
            false,
            &log,
            &base,
        )
        .expect_err("a non-zero run_once command must fail the stage");
        let _ = err;
    }

    /// `run_once: true` ignores the per-artifact `ids` / `artifacts` filters and still runs once.
    #[test]
    fn before_publish_run_once_ignores_artifact_filters() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let out = dir.join("flt.txt");
        let _ = std::fs::remove_file(&out);
        let out_s = out.display().to_string().replace('\\', "/");

        let log = test_logger();
        // Only LinuxPackage artifacts exist; filter asks for Checksum (no match).
        let artifacts = vec![pkg_artifact("foo", "a.deb")];
        let base = TemplateVars::new();
        run_before_publish_entry(
            &HookEntry::Structured(StructuredHook {
                cmd: format!("echo ran >> {out_s}"),
                run_once: true,
                artifacts: Some(BeforePublishArtifactFilter::Checksum),
                ids: Some(vec!["nonexistent".to_string()]),
                ..Default::default()
            }),
            test_entry_key(),
            &artifacts,
            false,
            &log,
            &base,
        )
        .expect("run_once entry must run despite non-matching filters");

        let contents = std::fs::read_to_string(&out).unwrap();
        assert_eq!(
            contents.lines().filter(|l| !l.is_empty()).count(),
            1,
            "run_once must fire exactly once regardless of artifact filters; got: {contents:?}"
        );
        let _ = std::fs::remove_file(&out);
    }

    /// `run_once: false` (and absent) runs the command once per matching artifact.
    #[test]
    fn before_publish_run_once_false_stays_per_artifact() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let out = dir.join("perart.txt");
        let _ = std::fs::remove_file(&out);

        let log = test_logger();
        let artifacts = vec![
            pkg_artifact("foo", "a.deb"),
            pkg_artifact("foo", "b.deb"),
            pkg_artifact("foo", "c.deb"),
        ];
        let base = TemplateVars::new();
        run_before_publish_entry(
            &HookEntry::Structured(StructuredHook {
                cmd: HookShell::on_this_host().append_line("{{ .ArtifactName }}", &out),
                run_once: false,
                ..Default::default()
            }),
            test_entry_key(),
            &artifacts,
            false,
            &log,
            &base,
        )
        .expect("per-artifact entry must run");

        let contents = std::fs::read_to_string(&out).unwrap();
        let mut lines: Vec<&str> = contents.lines().filter(|l| !l.is_empty()).collect();
        lines.sort_unstable();
        assert_eq!(
            lines,
            vec!["a.deb", "b.deb", "c.deb"],
            "run_once:false must fire once per artifact with per-artifact vars; got: {contents:?}"
        );
        let _ = std::fs::remove_file(&out);
    }

    /// The documented `$ANODIZER_ARTIFACT` env channel: a per-artifact
    /// `before_publish` hook that reads the ENVIRONMENT variable (not the
    /// template var) must see each artifact's filename. Proves the channel is
    /// wired.
    #[test]
    fn before_publish_binds_anodizer_artifact_env_per_artifact() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let out = dir.join("env.txt");
        let _ = std::fs::remove_file(&out);

        let log = test_logger();
        let artifacts = vec![
            pkg_artifact("foo", "a.deb"),
            pkg_artifact("foo", "b.deb"),
            pkg_artifact("foo", "c.deb"),
        ];
        let base = TemplateVars::new();
        // Read `$ANODIZER_ARTIFACT` from the process env — NOT `{{ .ArtifactName }}`
        // — so this fails if the env channel is unbound even when the template
        // var works.
        run_before_publish_entry(
            &HookEntry::Structured(StructuredHook {
                cmd: {
                    let shell = HookShell::on_this_host();
                    shell.append_line(&shell.var("ANODIZER_ARTIFACT"), &out)
                },
                run_once: false,
                ..Default::default()
            }),
            test_entry_key(),
            &artifacts,
            false,
            &log,
            &base,
        )
        .expect("per-artifact entry must run");

        let contents = std::fs::read_to_string(&out).unwrap();
        let mut lines: Vec<&str> = contents.lines().filter(|l| !l.is_empty()).collect();
        lines.sort_unstable();
        assert_eq!(
            lines,
            vec!["a.deb", "b.deb", "c.deb"],
            "$ANODIZER_ARTIFACT must carry each artifact's filename; got: {contents:?}"
        );
        let _ = std::fs::remove_file(&out);
    }

    /// The complementary contract: under `run_once: true`, `$ANODIZER_ARTIFACT`
    /// is NOT bound (the command iterates the dist dir itself). A hook that
    /// prints the bracketed env value must see it empty.
    #[test]
    fn before_publish_run_once_does_not_bind_anodizer_artifact_env() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let out = dir.join("env-once.txt");
        let _ = std::fs::remove_file(&out);

        let log = test_logger();
        let artifacts = vec![pkg_artifact("foo", "a.deb"), pkg_artifact("foo", "b.deb")];
        let base = TemplateVars::new();
        let shell = HookShell::on_this_host();
        run_before_publish_entry(
            &HookEntry::Structured(StructuredHook {
                cmd: shell.append_line(&format!("[{}]", shell.var("ANODIZER_ARTIFACT")), &out),
                run_once: true,
                ..Default::default()
            }),
            test_entry_key(),
            &artifacts,
            false,
            &log,
            &base,
        )
        .expect("run_once entry must run");

        let contents = std::fs::read_to_string(&out).unwrap();
        let lines: Vec<&str> = contents.lines().filter(|l| !l.is_empty()).collect();
        // A one-line cmd.exe script keeps an unset `%NAME%` as written.
        let unbound = match shell {
            HookShell::Sh => "[]",
            HookShell::Cmd => "[%ANODIZER_ARTIFACT%]",
        };
        assert_eq!(
            lines,
            vec![unbound],
            "run_once must fire exactly once with $ANODIZER_ARTIFACT unbound; got: {contents:?}"
        );
        let _ = std::fs::remove_file(&out);
    }

    // per-crate before / after lifecycle stages

    /// A crate config carrying a per-crate `before` (or `after`) lifecycle
    /// hook that appends `<phase>:<name>:{{ .Version }}` to `out_file`, so a
    /// test can assert which phase fired, for which crate, under which
    /// version scope. `phase` is the label written by the hook ("before" /
    /// "after"); whether it ends up in `.before` or `.after` is the caller's
    /// choice via `set_before`.
    fn crate_with_lifecycle(name: &str, out_file: &str, set_before: bool) -> CrateConfig {
        let phase = if set_before { "before" } else { "after" };
        let probe = format!("echo {phase}:{name}:{{{{ .Version }}}} >> {out_file}");
        let hooks = Some(HooksConfig {
            from_post: false,
            hooks: Some(vec![HookEntry::Simple(probe)]),
            post: None,
        });
        let mut c = CrateConfig {
            name: name.to_string(),
            path: ".".to_string(),
            tag_template: Some("v{{ .Version }}".to_string()),
            ..Default::default()
        };
        if set_before {
            c.before = hooks;
        } else {
            c.after = hooks;
        }
        c
    }

    /// `crates[].before` fires once per crate on the full-release path (empty
    /// selection), each scoped to that crate's own `Version`. This is the gap
    /// the new stage closes: a workspace-per-crate / lockstep-multi-crate full
    /// release previously no-op'd these hooks.
    #[test]
    fn per_crate_before_fires_once_per_crate_full_release() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let out = dir.join("before.txt");
        let _ = std::fs::remove_file(&out);
        let out_s = out.display().to_string().replace('\\', "/");

        let config = Config {
            crates: vec![
                crate_with_lifecycle("foo", &out_s, true),
                crate_with_lifecycle("bar", &out_s, true),
            ],
            ..Default::default()
        };
        let mut ctx = Context::new(config, ContextOptions::default());
        let log = ctx.logger("before");
        run_per_crate_lifecycle_with_resolver(
            &mut ctx,
            CrateLifecycleKind::Before,
            false,
            &log,
            &fixed_tag,
        )
        .expect("per-crate before must run");

        let contents = std::fs::read_to_string(&out).unwrap();
        // Exactly two firings — one per crate, no double-fire.
        assert_eq!(
            contents.matches("before:").count(),
            2,
            "before must fire exactly once per crate (no double-fire); got: {contents:?}"
        );
        assert!(
            contents.contains("before:foo:1.2.3"),
            "foo's before must render under foo's version; got: {contents:?}"
        );
        assert!(
            contents.contains("before:bar:9.9.9"),
            "bar's before must render under bar's version; got: {contents:?}"
        );
        let _ = std::fs::remove_file(&out);
    }

    /// A WORKSPACE-only crate's `crates[].before` fires on the plain-release
    /// path (empty selection): the scan covers the whole crate universe,
    /// workspace crates included, so a pure-`workspaces:` config gets the
    /// same hooks `--publish-only`'s per-crate loop already honors.
    #[test]
    fn per_crate_lifecycle_fires_for_workspace_only_crates() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let out = dir.join("ws-before.txt");
        let _ = std::fs::remove_file(&out);
        let out_s = out.display().to_string().replace('\\', "/");

        let config = Config {
            crates: vec![],
            workspaces: Some(vec![crate::config::WorkspaceConfig {
                name: "grp".to_string(),
                crates: vec![crate_with_lifecycle("foo", &out_s, true)],
                ..Default::default()
            }]),
            ..Default::default()
        };
        let mut ctx = Context::new(config, ContextOptions::default());
        let log = ctx.logger("before");
        run_per_crate_lifecycle_with_resolver(
            &mut ctx,
            CrateLifecycleKind::Before,
            false,
            &log,
            &fixed_tag,
        )
        .expect("workspace crate's per-crate before must run");

        let contents = std::fs::read_to_string(&out).unwrap();
        assert!(
            contents.contains("before:foo:1.2.3"),
            "workspace-only crate's before hook must fire on the plain-release path; got: {contents:?}"
        );
        let _ = std::fs::remove_file(&out);
    }

    /// A WORKSPACE-only crate's `crates[].before_publish` fires on the
    /// plain-release path (empty selection) — same universe conversion as the
    /// lifecycle hooks, on the publish-head path.
    #[test]
    fn per_crate_before_publish_fires_for_workspace_only_crates() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let out = dir.join("ws-before-publish.txt");
        let _ = std::fs::remove_file(&out);
        let out_s = out.display().to_string().replace('\\', "/");

        let config = Config {
            crates: vec![],
            workspaces: Some(vec![crate::config::WorkspaceConfig {
                name: "grp".to_string(),
                crates: vec![crate_with_before_publish("foo", &out_s)],
                ..Default::default()
            }]),
            ..Default::default()
        };
        let mut ctx = Context::new(config, ContextOptions::default());
        ctx.artifacts.add(pkg_artifact("foo", "foo_1.2.3.deb"));

        let log = ctx.logger("before-publish");
        run_per_crate_before_publish_with_resolver(&mut ctx, false, &log, &fixed_tag)
            .expect("workspace crate's before_publish must run");

        let contents = std::fs::read_to_string(&out).unwrap();
        assert!(
            contents.contains("foo:1.2.3:foo_1.2.3.deb"),
            "workspace-only crate's before_publish hook must fire on the plain-release path; got: {contents:?}"
        );
        let _ = std::fs::remove_file(&out);
    }

    /// `crates[].after` fires once per crate on the full-release path, scoped
    /// per crate — the tail counterpart of the before test.
    #[test]
    fn per_crate_after_fires_once_per_crate_full_release() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let out = dir.join("after.txt");
        let _ = std::fs::remove_file(&out);
        let out_s = out.display().to_string().replace('\\', "/");

        let config = Config {
            crates: vec![
                crate_with_lifecycle("foo", &out_s, false),
                crate_with_lifecycle("bar", &out_s, false),
            ],
            ..Default::default()
        };
        let mut ctx = Context::new(config, ContextOptions::default());
        let log = ctx.logger("after");
        run_per_crate_lifecycle_with_resolver(
            &mut ctx,
            CrateLifecycleKind::After,
            false,
            &log,
            &fixed_tag,
        )
        .expect("per-crate after must run");

        let contents = std::fs::read_to_string(&out).unwrap();
        assert_eq!(
            contents.matches("after:").count(),
            2,
            "after must fire exactly once per crate; got: {contents:?}"
        );
        assert!(
            contents.contains("after:foo:1.2.3") && contents.contains("after:bar:9.9.9"),
            "each crate's after must render under its own version; got: {contents:?}"
        );
        let _ = std::fs::remove_file(&out);
    }

    /// Lockstep-with-multiple-publisher-crates: every crate shares one version
    /// (the `fixed_lockstep` resolver hands all crates the same tag), and
    /// `before` still fires once per crate — parity with `before_publish` /
    /// the publishers, which iterate per crate in lockstep too.
    #[test]
    fn per_crate_before_fires_per_crate_in_lockstep() {
        fn fixed_lockstep(_ctx: &Context, _c: &CrateConfig) -> Option<String> {
            Some("v2.0.0".to_string())
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let out = dir.join("lockstep.txt");
        let _ = std::fs::remove_file(&out);
        let out_s = out.display().to_string().replace('\\', "/");

        let config = Config {
            crates: vec![
                crate_with_lifecycle("foo", &out_s, true),
                crate_with_lifecycle("bar", &out_s, true),
            ],
            ..Default::default()
        };
        let mut ctx = Context::new(config, ContextOptions::default());
        let log = ctx.logger("before");
        run_per_crate_lifecycle_with_resolver(
            &mut ctx,
            CrateLifecycleKind::Before,
            false,
            &log,
            &fixed_lockstep,
        )
        .expect("per-crate before must run in lockstep");

        let contents = std::fs::read_to_string(&out).unwrap();
        assert_eq!(
            contents.matches("before:").count(),
            2,
            "lockstep multi-crate must still fire before once per crate; got: {contents:?}"
        );
        assert!(
            contents.contains("before:foo:2.0.0") && contents.contains("before:bar:2.0.0"),
            "both crates share the lockstep version; got: {contents:?}"
        );
        let _ = std::fs::remove_file(&out);
    }

    /// With a non-empty `selected_crates` (the publish-only per-crate loop's
    /// single entry, or an explicit `--crate` subset), only the selected
    /// crate's per-crate `before` fires — proving no sibling leak AND that
    /// firing exactly the single selected crate's hook once is what
    /// publish-only's per-crate loop would produce (one stage invocation per
    /// crate, each with `selected_crates=[one]`).
    #[test]
    fn per_crate_before_honors_selected_crates_single_fire() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let out = dir.join("selected.txt");
        let _ = std::fs::remove_file(&out);
        let out_s = out.display().to_string().replace('\\', "/");

        let config = Config {
            crates: vec![
                crate_with_lifecycle("foo", &out_s, true),
                crate_with_lifecycle("bar", &out_s, true),
            ],
            ..Default::default()
        };
        let opts = ContextOptions {
            selected_crates: vec!["foo".to_string()],
            ..Default::default()
        };
        let mut ctx = Context::new(config, opts);
        let log = ctx.logger("before");
        run_per_crate_lifecycle_with_resolver(
            &mut ctx,
            CrateLifecycleKind::Before,
            false,
            &log,
            &fixed_tag,
        )
        .expect("selected per-crate before must run");

        let contents = std::fs::read_to_string(&out).unwrap();
        assert_eq!(
            contents.matches("before:").count(),
            1,
            "exactly the single selected crate's hook fires once; got: {contents:?}"
        );
        assert!(
            contents.contains("before:foo:1.2.3"),
            "selected crate foo's before must fire; got: {contents:?}"
        );
        assert!(
            !contents.contains("bar"),
            "unselected crate bar's before must NOT fire; got: {contents:?}"
        );
        let _ = std::fs::remove_file(&out);
    }

    /// A config with NO per-crate `before` / `after` block is a no-op
    /// (single-crate / lockstep parity — the top-level `before:` / `after:`
    /// fire separately in the dispatcher).
    #[test]
    fn per_crate_lifecycle_noop_without_block() {
        let config = Config {
            crates: vec![CrateConfig {
                name: "foo".to_string(),
                path: ".".to_string(),
                tag_template: Some("v{{ .Version }}".to_string()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut ctx = Context::new(config, ContextOptions::default());
        let log = ctx.logger("before");
        run_per_crate_lifecycle_with_resolver(
            &mut ctx,
            CrateLifecycleKind::Before,
            false,
            &log,
            &fixed_tag,
        )
        .expect("absent per-crate before must be a no-op");
        run_per_crate_lifecycle_with_resolver(
            &mut ctx,
            CrateLifecycleKind::After,
            false,
            &log,
            &fixed_tag,
        )
        .expect("absent per-crate after must be a no-op");
    }

    #[test]
    fn hook_cmd_summary_takes_first_line_and_truncates() {
        // Short single-line: returned verbatim (trimmed).
        assert_eq!(
            hook_cmd_summary("  cargo fmt --check  "),
            "cargo fmt --check"
        );
        // Multi-line: only the first line names the hook.
        assert_eq!(
            hook_cmd_summary("cargo build\ncargo test\ncargo clippy"),
            "cargo build"
        );
        // Over the cap: truncated with an ellipsis, never flooding the log.
        let long = "x".repeat(200);
        let summary = hook_cmd_summary(&long);
        assert!(
            summary.ends_with('…'),
            "long command must be elided: {summary}"
        );
        assert_eq!(summary.chars().count(), 81, "80 chars + the ellipsis");
    }

    /// The `on_error` example the release-resilience page gives for a
    /// Windows host without `sh`, where the hook runs through `cmd.exe`.
    const WINDOWS_ON_ERROR_EXAMPLE: &str = r#"powershell -NoProfile -Command "anodizer notify --raw -- ('failed: ' + ($env:ANODIZER_ERROR -replace ('(\\*)' + [char]34), ('$1$1\' + [char]34) -replace '(\\+)$', '$1$1'))""#;

    #[test]
    fn the_release_resilience_page_shows_the_windows_example_the_hook_test_runs() {
        use crate::test_helpers::docs_pages::{fenced_blocks, read_docs_page};
        let page = read_docs_page("advanced/release-resilience.md");
        let cmds: Vec<String> = fenced_blocks(&page)
            .into_iter()
            .filter(|block| block.language() == "yaml")
            .filter_map(|block| {
                serde_yaml_ng::from_str::<Vec<serde_yaml_ng::Value>>(&block.body).ok()
            })
            .flatten()
            .filter_map(|hook| hook.get("cmd")?.as_str().map(str::to_string))
            .collect();
        assert!(
            cmds.iter().any(|cmd| cmd == WINDOWS_ON_ERROR_EXAMPLE),
            "the page's PowerShell example must be the command \
             the_windows_on_error_example_passes_any_error_text_as_one_argument runs; \
             the page's hook commands: {cmds:#?}"
        );

        // The `publish.on_error` field documentation shows the same command,
        // in the schema and in the configuration reference generated from it.
        let schema_path =
            crate::test_helpers::docs_pages::repo_root().join("docs/site/static/schema.json");
        let schema: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&schema_path).unwrap()).unwrap();
        fn descriptions(value: &serde_json::Value, out: &mut Vec<String>) {
            match value {
                serde_json::Value::Object(map) => {
                    for (key, item) in map {
                        match item {
                            serde_json::Value::String(text) if key == "description" => {
                                out.push(text.clone())
                            }
                            _ => descriptions(item, out),
                        }
                    }
                }
                serde_json::Value::Array(items) => {
                    items.iter().for_each(|item| descriptions(item, out))
                }
                _ => {}
            }
        }
        let mut found = Vec::new();
        descriptions(&schema, &mut found);
        assert!(
            found.iter().any(|d| d.contains(WINDOWS_ON_ERROR_EXAMPLE)),
            "the schema's publish.on_error description shows the PowerShell example"
        );
        assert!(
            read_docs_page("reference/configuration.md").contains(WINDOWS_ON_ERROR_EXAMPLE),
            "the configuration reference shows the PowerShell example"
        );
    }

    /// The documented PowerShell example, run through `cmd.exe` by the same
    /// shell runner an `on_error` hook uses, hands `anodizer` the error text as one argument after
    /// `--`, whatever quotes, backslashes or `cmd.exe` characters it holds.
    /// An `anodizer.exe` that records its arguments stands in for the real
    /// one.
    #[cfg(windows)]
    #[test]
    fn the_windows_on_error_example_passes_any_error_text_as_one_argument() {
        let tmp = tempfile::tempdir().unwrap();
        let probe_src = tmp.path().join("probe.rs");
        std::fs::write(
            &probe_src,
            "fn main() {\n    let out = std::env::var(\"ARGV_OUT\").unwrap();\n    let args: Vec<String> = std::env::args().skip(1).collect();\n    std::fs::write(out, args.join(\"\\n\")).unwrap();\n}\n",
        )
        .unwrap();
        let status = std::process::Command::new("rustc")
            .arg("-o")
            .arg(tmp.path().join("anodizer.exe"))
            .arg(&probe_src)
            .status()
            .expect("rustc runs");
        assert!(status.success(), "the argument probe compiles");

        let system_root = std::env::var("SystemRoot").expect("SystemRoot is set");
        let child_path = format!(
            "{};{system_root}\\System32;{system_root}\\System32\\WindowsPowerShell\\v1.0",
            tmp.path().display()
        );
        // The shell is chosen from the hook's PATH and then the process PATH.
        // Both are given as the restricted PATH, so the example runs through
        // cmd.exe on a host with Git's sh installed too, without changing
        // the PATH other tests read.
        let restricted = std::ffi::OsStr::new(&child_path);
        let pwned = tmp.path().join("pwned.txt");
        let payloads = [
            r#"x" --allow-secrets --skip "y"#.to_string(),
            r#"x\" --allow-secrets --skip \"y"#.to_string(),
            r"upload failed in C:\dist\".to_string(),
            format!(
                r#"a%PATH%b & echo INJECTED > "{}" ^ | 'q' $(echo SUB)"#,
                pwned.display()
            ),
        ];
        for (i, payload) in payloads.iter().enumerate() {
            let argv_out = tmp.path().join(format!("argv-{i}.txt"));
            let mut cmd = crate::tool_detect::shell_command_on(
                WINDOWS_ON_ERROR_EXAMPLE,
                Some(restricted),
                Some(restricted),
            )
            .expect("the batch file is written");
            assert_eq!(cmd.shell(), "cmd.exe", "with no sh on PATH");
            let status = cmd
                .env("PATH", &child_path)
                .env("ANODIZER_ERROR", payload)
                .env("ARGV_OUT", &argv_out)
                .recorded_status()
                .expect("the example hook runs");
            assert!(status.success(), "error text {payload:?}");
            let argv = std::fs::read_to_string(&argv_out).expect("the probe ran");
            assert_eq!(
                argv.split('\n').collect::<Vec<_>>(),
                [
                    "notify",
                    "--raw",
                    "--",
                    format!("failed: {payload}").as_str()
                ],
                "error text {payload:?}"
            );
        }
        assert!(!pwned.exists(), "the error text ran as a command");
    }
    /// A top-level `before_publish:` entry renders, and reads its `if:`, in
    /// the scope of each artifact's crate, so a separately tagged crate's
    /// artifact sees its own `Version`; a `run_once` entry renders in the
    /// release owner's scope.
    #[cfg(feature = "test-helpers")]
    #[test]
    fn a_top_level_before_publish_entry_reads_each_artifacts_crate_in_every_config_mode() {
        use crate::test_helpers::tag_families::{
            SCOPE_MODES, scope_mode_config, scope_mode_ctx, scope_mode_version, two_family_repo,
        };
        let repo = two_family_repo();
        let shell = HookShell::on_this_host();
        for mode in SCOPE_MODES {
            let tmp = tempfile::tempdir().unwrap();
            let gated = tmp.path().join("gated.txt");
            let every = tmp.path().join("every.txt");
            let once = tmp.path().join("once.txt");
            let mut config = scope_mode_config(mode, |c| {
                if c.name == "app" {
                    c.release = Some(crate::config::ReleaseConfig::default());
                }
            });
            config.before_publish = Some(HooksConfig {
                from_post: false,
                hooks: Some(vec![
                    structured(
                        &shell.append_literal("{{ .ArtifactName }}", &gated),
                        Some("{{ eq .Version \"2.0.0\" }}"),
                    ),
                    structured(
                        &shell.append_literal("{{ .ArtifactName }}={{ .Version }}", &every),
                        None,
                    ),
                    HookEntry::Structured(StructuredHook {
                        cmd: shell.append_literal("{{ .Version }}", &once),
                        run_once: true,
                        ..Default::default()
                    }),
                ]),
                post: None,
            });
            let crates: Vec<String> = config.crates.iter().map(|c| c.name.clone()).collect();
            let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
            for name in &crates {
                ctx.artifacts
                    .add(pkg_artifact(name, &format!("{name}.deb")));
            }
            let log = ctx.logger("before-publish");
            before_publish_stage_inner(
                &mut ctx,
                false,
                &log,
                &crate::crate_scope::resolve_crate_tag,
            )
            .unwrap_or_else(|e| panic!("{mode}: {e:#}"));

            let read = |path: &std::path::Path| {
                crate::test_helpers::shell_script::read_output(path).unwrap_or_default()
            };
            let expected_gated: String = crates
                .iter()
                .filter(|c| scope_mode_version(mode, c) == "2.0.0")
                .map(|c| format!("{c}.deb\n"))
                .collect();
            assert_eq!(read(&gated), expected_gated, "{mode}: the gated entry");
            let expected_every: String = crates
                .iter()
                .map(|c| format!("{c}.deb={}\n", scope_mode_version(mode, c)))
                .collect();
            assert_eq!(read(&every), expected_every, "{mode}: every artifact");
            assert_eq!(
                read(&once),
                format!("{}\n", scope_mode_version(mode, "app")),
                "{mode}: run_once renders in the release owner's scope"
            );
        }
    }

    #[test]
    fn a_before_publish_gate_of_a_crate_with_no_release_tag_reads_as_active_with_one_warning_in_every_config_mode()
     {
        use crate::test_helpers::tag_families::{
            SCOPE_MODES, scope_mode_config, scope_mode_ctx, two_family_repo,
        };
        let repo = two_family_repo();
        let shell = HookShell::on_this_host();
        for mode in SCOPE_MODES {
            let tmp = tempfile::tempdir().unwrap();
            let gated = tmp.path().join("gated.txt");
            let mut config = scope_mode_config(mode, |c| {
                if c.name == "app" {
                    c.release = Some(crate::config::ReleaseConfig::default());
                    if mode == "per-crate" {
                        c.tag_template = Some("never-v{{ .Version }}".to_string());
                    }
                }
            });
            // Off under core's 1.0.0 and app's 2.0.0 alike, so only reading
            // the gate as active runs it.
            config.before_publish = Some(HooksConfig {
                from_post: false,
                hooks: Some(vec![structured(
                    &shell.append_literal("{{ .ArtifactName }}", &gated),
                    Some("{{ eq .Version \"9.9.9\" }}"),
                )]),
                post: None,
            });
            let crates: Vec<String> = config.crates.iter().map(|c| c.name.clone()).collect();
            let capture = crate::log::LogCapture::new();
            let mut ctx = scope_mode_ctx(repo.path(), config, ContextOptions::default());
            ctx.with_log_capture(capture.clone());
            for name in &crates {
                ctx.artifacts
                    .add(pkg_artifact(name, &format!("{name}.deb")));
                ctx.artifacts
                    .add(pkg_artifact(name, &format!("{name}.rpm")));
            }
            let log = ctx.logger("before-publish");
            before_publish_stage_inner(
                &mut ctx,
                false,
                &log,
                &crate::crate_scope::resolve_crate_tag,
            )
            .unwrap_or_else(|e| panic!("{mode}: {e:#}"));

            let ran = crate::test_helpers::shell_script::read_output(&gated).unwrap_or_default();
            let warnings: Vec<String> = capture
                .warn_messages()
                .into_iter()
                .filter(|m| m.contains("no release tag"))
                .collect();
            if mode == "per-crate" {
                assert_eq!(
                    ran, "app.deb\napp.rpm\n",
                    "{mode}: app's gate reads as active"
                );
                assert_eq!(
                    warnings,
                    vec![crate::entry_gate::untagged_gate_warning("app")],
                    "{mode}: one warning for the crate"
                );
            } else {
                assert_eq!(ran, "", "{mode}: the shared version keeps the gate off");
                assert!(warnings.is_empty(), "{mode}: {warnings:?}");
            }
        }
    }
}

#[cfg(test)]
mod per_artifact_target_tests {
    use super::*;
    use crate::artifact::ArtifactKind;

    fn artifact(target: Option<&str>, level: Option<&str>) -> Artifact {
        Artifact {
            kind: ArtifactKind::Binary,
            name: "app".to_string(),
            path: std::path::PathBuf::from("dist/app"),
            target: target.map(str::to_string),
            crate_name: "app".to_string(),
            metadata: level
                .map(|l| ("amd64_variant".to_string(), l.to_string()))
                .into_iter()
                .collect(),
            size: None,
        }
    }

    /// A `before_publish` hook renders the artifact's own target variant, and
    /// an artifact with no target carries none over from the one before it.
    #[test]
    fn a_before_publish_hook_renders_the_artifacts_target_variant() {
        let mut vars = TemplateVars::new();
        for (target, level, expected) in [
            (Some("x86_64-unknown-linux-gnu"), None, "linux_amd64_gnu"),
            (Some("x86_64-unknown-linux-musl"), None, "linux_amd64_musl"),
            (
                Some("x86_64-unknown-linux-gnu"),
                Some("v3"),
                "linux_amd64v3_gnu",
            ),
            (None, None, "_"),
        ] {
            bind_per_artifact_vars(&mut vars, &artifact(target, level));
            assert_eq!(
                template::render("{{ Os }}_{{ Arch }}{{ targetVariant . }}", &vars).unwrap(),
                expected,
                "{target:?} {level:?}"
            );
        }
    }
}
