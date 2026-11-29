//! The root hook lanes — `before:` / `after:` / `always:` — shared by every
//! command that brackets its work in them.
//!
//! `anodizer release` and `anodizer build` both open the bracket at the root
//! `before:` hooks and close it at the root `always:` hooks, so the lane
//! runners live here rather than inside either command: one definition means
//! the two commands cannot drift on when a lane fires or on what a failing
//! hook does to the run's exit.
//!
//! Firing `always:` at a command's single top-level exit (rather than in a
//! post-pipeline tail next to `after:`) is what makes its coverage total: the
//! release's `--split` build leg stops at the build stage and never reaches
//! that tail, so teardown wired there would silently never run on a shard.

use anodizer_core::config::Config;
use anodizer_core::context::Context;
use anodizer_core::hooks::HookRunContext;
use anodizer_core::log::StageLogger;
use anyhow::Result;

/// The variables a root hook lane renders with: the scope of a crate this
/// run released ([`anodizer_core::crate_scope::release_owner_vars`]), so a
/// run of several tag families reports one of its own releases in every
/// lane. An owner tag that
/// is not a version leaves the run's own variables, with one warning, since
/// a hook lane is no place to fail a release over its scope.
pub(crate) fn root_hook_vars(
    ctx: &Context,
    lane: &str,
    log: &StageLogger,
) -> anodizer_core::template::TemplateVars {
    anodizer_core::crate_scope::release_owner_vars(ctx).unwrap_or_else(|e| {
        log.warn(&format!(
            "the {lane} hooks render with the run's own variables, as the release owner's scope \
             could not be read: {e:#}"
        ));
        let mut vars = ctx.template_vars().clone();
        if vars.get("ReleaseURL").is_none() {
            vars.set("ReleaseURL", "");
        }
        vars
    })
}

/// Fire the root `before:` hooks — the head of the bracket, ahead of any
/// stage that produces or mutates anything.
///
/// Honors `--skip=before`. A config with no `before:` block is a no-op. A
/// hook's failure aborts the run before the first stage executes.
pub(crate) fn run_root_before_hooks(
    ctx: &Context,
    config: &Config,
    dry_run: bool,
    log: &StageLogger,
) -> Result<()> {
    if ctx.should_skip("before") {
        return Ok(());
    }
    let Some(block) = config.before.as_ref() else {
        return Ok(());
    };
    let Some(hooks) = block.hooks.as_deref() else {
        return Ok(());
    };
    let vars = root_hook_vars(ctx, "before", log);
    anodizer_core::hooks::run_hooks(
        hooks,
        "before",
        &config.block_hook_key("before", block),
        HookRunContext::new(dry_run, log, Some(&vars)),
    )
}

/// Fire the root `after:` hooks — the success lane, run once the command's
/// work has completed without error.
///
/// Honors `--skip=after`. A failed run never reaches them; teardown that must
/// happen either way belongs in `always:`. A config with no `after:` block is
/// a no-op.
///
/// Canonical key is `after.hooks:`. The legacy `after.post:` spelling is
/// folded into `hooks:` at config-parse time by
/// `HooksConfig::merge_hook_aliases`, so this reader only needs the
/// canonical field.
pub(crate) fn run_root_after_hooks(
    ctx: &Context,
    config: &Config,
    dry_run: bool,
    log: &StageLogger,
) -> Result<()> {
    if ctx.should_skip("after") {
        return Ok(());
    }
    let Some(block) = config.after.as_ref() else {
        return Ok(());
    };
    let Some(hooks) = block.hooks.as_deref() else {
        return Ok(());
    };
    let vars = root_hook_vars(ctx, "after", log);
    anodizer_core::hooks::run_hooks(
        hooks,
        "after",
        &config.block_hook_key("after", block),
        HookRunContext::new(dry_run, log, Some(&vars)),
    )
}

/// Fire the after lanes: each selected crate's `crates[].after` hooks, in
/// crate order, then the root `after:` hooks. `only` narrows the crate lane
/// to the named crates (the crates a publish-only dist carries).
///
/// A failed crate hook still lets every other crate's hooks run; the root
/// lane runs only when every crate's lane succeeded, and `root` is true.
pub(crate) fn run_after_lanes(
    ctx: &mut Context,
    config: &Config,
    only: Option<&[String]>,
    root: bool,
    dry_run: bool,
    log: &StageLogger,
) -> Result<()> {
    anodizer_core::hooks::run_crate_lifecycle_lane(
        ctx,
        anodizer_core::hooks::CrateLifecycleKind::After,
        only,
        dry_run,
        log,
    )?;
    if !root {
        return Ok(());
    }
    run_root_after_hooks(ctx, config, dry_run, log)
}

/// [`run_after_lanes`] for a release run, which fires them once per release
/// (`crate_scope::after_lanes_held`): a `--prepare` run fires none; when a
/// crate the run carries has a GitHub release, the run that publishes it
/// fires them, the leg the announce stage also runs from; otherwise the run
/// without a `--publishers` list fires them at its end. In a release split
/// across legs that is before any publisher a later leg runs: anodizer's
/// own workflow publishes npm, PyPI and crates.io on a leg after it. The
/// root lane fires once per tag: a run the operator split by crate that
/// does not carry the crate owning a shared tag fires its crates' lanes and
/// leaves the root lane to the run that carries the owner
/// (`crate_scope::root_after_lane_held`).
///
/// A run that holds them back prints the reason
/// (`AfterLanesHeld::line`, `root_after_lane_held_line`) when it has an
/// after hook to fire.
pub(crate) fn run_release_after_lanes(
    ctx: &mut Context,
    config: &Config,
    only: Option<&[String]>,
    dry_run: bool,
    log: &StageLogger,
) -> Result<()> {
    if let Some(held) = anodizer_core::crate_scope::after_lanes_held(ctx, only) {
        if !ctx.should_skip("after") && after_lanes_configured(ctx, config, only) {
            log.status(held.line());
        }
        return Ok(());
    }
    let root_owner = anodizer_core::crate_scope::root_after_lane_held(ctx, only);
    if let Some(owner) = &root_owner
        && !ctx.should_skip("after")
        && root_after_configured(config)
    {
        log.status(&anodizer_core::crate_scope::root_after_lane_held_line(
            owner,
        ));
    }
    run_after_lanes(ctx, config, only, root_owner.is_none(), dry_run, log)
}

fn root_after_configured(config: &Config) -> bool {
    config
        .after
        .as_ref()
        .and_then(|b| b.hooks.as_ref())
        .is_some_and(|h| !h.is_empty())
}

/// Whether the run has an after hook to fire: a root one, or one of a crate
/// the after lane would run for (the selected crates, narrowed to `only`).
fn after_lanes_configured(ctx: &Context, config: &Config, only: Option<&[String]>) -> bool {
    let has = |b: Option<&anodizer_core::config::HooksConfig>| {
        b.and_then(|b| b.hooks.as_ref())
            .is_some_and(|h| !h.is_empty())
    };
    root_after_configured(config)
        || config
            .selected_crates(&ctx.options.selected_crates)
            .into_iter()
            .filter(|c| only.is_none_or(|names| names.iter().any(|n| n == &c.name)))
            .any(|c| has(c.after.as_ref()))
}

/// Fire the root `always:` hooks and resolve the run's final result.
///
/// `outcome` is whatever the rest of the command produced. The hooks see it
/// through `{{ .Success }}` / `{{ .Error }}` and the matching `ANODIZER_*`
/// env vars, then:
///
/// - failure path — a hook's own failure is logged as a warning and
///   `outcome`'s original error is returned unchanged, so the operator
///   still sees what actually broke the run;
/// - success path — there is no error to mask, so a hook failure becomes
///   the run's error, matching `after:`.
///
/// Dry-run previews the hooks instead of executing them (the standard
/// hook-runner behavior).
///
/// Honors `--skip=always`, which suppresses the lane and passes `outcome`
/// through untouched. Skipping the `finally` lane is the operator's call:
/// `--skip=before` already suppresses the setup lane, and a teardown that
/// still fires against state nothing staged is the incoherent half of that
/// pair. The consequence is that teardown does not run.
pub(crate) fn finish_with_always_hooks(
    ctx: &Context,
    outcome: Result<()>,
    log: &StageLogger,
) -> Result<()> {
    if ctx.should_skip("always") {
        return outcome;
    }
    let Some(block) = ctx.config.always.as_ref() else {
        return outcome;
    };
    let Some(hooks) = block.hooks.as_deref() else {
        return outcome;
    };
    if hooks.is_empty() {
        return outcome;
    }

    let success = outcome.is_ok();
    let error_text = outcome
        .as_ref()
        .err()
        .map(|err| format!("{err:#}"))
        .unwrap_or_default();

    let mut vars = root_hook_vars(ctx, "always", log);
    // A real `Value::Bool` so `{% if Success %}` branches instead of always
    // taking the truthy arm on the string "false".
    vars.set_bool("Success", success);
    vars.set("Error", &error_text);
    // Built from the local values rather than read back out of `vars`:
    // `set_bool` writes the structured map, which `TemplateVars::get` does
    // not see, so a get-based export would ship an empty ANODIZER_SUCCESS.
    //
    // Same injection-safety rationale as the per-publisher failure hooks:
    // `{{ .Error }}` carries remote-controlled text (HTTP bodies,
    // subprocess stderr), so hooks read `"$ANODIZER_ERROR"` instead of
    // interpolating it into the command string.
    let env: Vec<(String, String)> = vec![
        (
            "ANODIZER_SUCCESS".to_string(),
            if success { "true" } else { "false" }.to_string(),
        ),
        ("ANODIZER_ERROR".to_string(), error_text),
        (
            "ANODIZER_VERSION".to_string(),
            vars.get("Version").cloned().unwrap_or_default(),
        ),
        (
            "ANODIZER_TAG".to_string(),
            vars.get("Tag").cloned().unwrap_or_default(),
        ),
    ];

    let hook_ctx = HookRunContext::new(ctx.is_dry_run(), log, Some(&vars)).with_extra_env(&env);
    let key = ctx.config.block_hook_key("always", block);
    match anodizer_core::hooks::run_hooks(hooks, "always", &key, hook_ctx) {
        Ok(()) => outcome,
        Err(hook_err) => match outcome {
            Err(original) => {
                log.warn(&format!(
                    "always hook failed (ignored — a teardown hook never masks the \
                     run failure it is cleaning up after): {hook_err:#}"
                ));
                Err(original)
            }
            Ok(()) => Err(hook_err),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use anodizer_core::config::{HookEntry, HooksConfig, StructuredHook};
    use anodizer_core::context::ContextOptions;
    use anodizer_core::log::Verbosity;

    /// Root `always:` parses identically in all three config modes — a
    /// root-level hook block like `before:` / `after:` / `on_error:`, so
    /// single-crate, lockstep, and per-crate configs resolve the same hook
    /// list.
    #[test]
    fn always_hooks_parse_in_every_config_mode() {
        for (label, yaml) in [
            (
                "single-crate",
                "project_name: app\nalways:\n  hooks:\n    - ./teardown.sh\ncrates:\n  - name: app\n    path: \".\"\n",
            ),
            (
                "lockstep",
                "project_name: ws\nalways:\n  hooks:\n    - ./teardown.sh\nworkspaces:\n  - name: ws\n    crates:\n      - name: a\n        path: crates/a\n        tag_template: \"v{{ Version }}\"\n",
            ),
            (
                "per-crate",
                "project_name: ws\nalways:\n  hooks:\n    - ./teardown.sh\nworkspaces:\n  - name: ws\n    crates:\n      - name: a\n        path: crates/a\n        tag_template: \"a-v{{ Version }}\"\n",
            ),
        ] {
            let config: Config = serde_yaml_ng::from_str(yaml)
                .unwrap_or_else(|e| panic!("{label}: config must parse: {e}"));
            let hooks = config
                .always
                .as_ref()
                .and_then(|h| h.hooks.as_deref())
                .unwrap_or_default();
            assert_eq!(hooks.len(), 1, "{label}: one always hook resolves");
        }
    }

    /// A `Context` whose root `always:` block runs `cmd`.
    #[cfg(unix)]
    fn ctx_with_always(cmd: String) -> Context {
        let config = Config {
            always: Some(HooksConfig {
                from_post: false,
                hooks: Some(vec![HookEntry::Structured(StructuredHook {
                    cmd,
                    ..Default::default()
                })]),
                post: None,
            }),
            ..Default::default()
        };
        Context::new(config, ContextOptions::default())
    }

    /// On the success path the hooks see `Success=true` and an empty
    /// `ANODIZER_ERROR`.
    #[test]
    #[cfg(unix)]
    fn always_hooks_fire_on_success_with_outcome_env() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("fired.txt");
        let ctx = ctx_with_always(format!(
            "printf '%s\\n' \"success=$ANODIZER_SUCCESS err=[$ANODIZER_ERROR]\" >> {}",
            out.display()
        ));
        let log = StageLogger::new("test", Verbosity::Quiet);
        finish_with_always_hooks(&ctx, Ok(()), &log).expect("success path must stay Ok");
        let fired = std::fs::read_to_string(&out).expect("hook must have fired");
        assert!(
            fired.contains("success=true") && fired.contains("err=[]"),
            "success run must export success=true and an empty error: {fired}"
        );
    }

    /// On the failure path the hooks see `Success=false` plus the error
    /// text, and the original error is what the run returns.
    #[test]
    #[cfg(unix)]
    fn always_hooks_fire_on_failure_and_preserve_the_original_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("fired.txt");
        let ctx = ctx_with_always(format!(
            "printf '%s\\n' \"success=$ANODIZER_SUCCESS err=$ANODIZER_ERROR\" >> {}",
            out.display()
        ));
        let log = StageLogger::new("test", Verbosity::Quiet);
        let err =
            finish_with_always_hooks(&ctx, Err(anyhow::anyhow!("sign stage failed: boom")), &log)
                .expect_err("the pipeline error must survive");
        assert!(
            format!("{err:#}").contains("sign stage failed: boom"),
            "original error must be returned verbatim: {err:#}"
        );
        let fired = std::fs::read_to_string(&out).expect("hook must have fired");
        assert!(
            fired.contains("success=false") && fired.contains("err=sign stage failed: boom"),
            "failed run must export success=false and the error text: {fired}"
        );
    }

    /// A failing `always:` hook on the failure path is a warning, never a
    /// replacement for the pipeline error the operator needs to see.
    #[test]
    #[cfg(unix)]
    fn failing_always_hook_never_masks_the_pipeline_error() {
        let ctx = ctx_with_always("exit 3".to_string());
        let log = StageLogger::new("test", Verbosity::Quiet);
        let err = finish_with_always_hooks(&ctx, Err(anyhow::anyhow!("publish failed: 502")), &log)
            .expect_err("failure path must stay Err");
        let rendered = format!("{err:#}");
        assert!(
            rendered.contains("publish failed: 502"),
            "the pipeline error must be the returned one: {rendered}"
        );
    }

    /// A failing `always:` hook on the success path has no error to mask,
    /// so it fails the run — the same contract `after:` has.
    #[test]
    #[cfg(unix)]
    fn failing_always_hook_fails_an_otherwise_successful_run() {
        let ctx = ctx_with_always("exit 3".to_string());
        let log = StageLogger::new("test", Verbosity::Quiet);
        finish_with_always_hooks(&ctx, Ok(()), &log)
            .expect_err("a failing teardown must fail a successful run");
    }

    /// With no root `always:` configured the outcome passes through
    /// untouched on both paths.
    #[test]
    fn always_without_hooks_passes_the_outcome_through() {
        let ctx = Context::new(Config::default(), ContextOptions::default());
        let log = StageLogger::new("test", Verbosity::Quiet);
        finish_with_always_hooks(&ctx, Ok(()), &log).expect("Ok passes through");
        let err = finish_with_always_hooks(&ctx, Err(anyhow::anyhow!("boom")), &log)
            .expect_err("Err passes through");
        assert!(format!("{err:#}").contains("boom"));
    }

    /// Each root lane's `--skip` token suppresses that lane and only that
    /// lane. Driven through the real runners with `before:` / `after:` /
    /// `always:` all configured, so the assertion is the exact set of hooks
    /// that executed rather than one lane's presence.
    #[test]
    #[cfg(unix)]
    fn each_root_lane_skip_token_suppresses_only_its_own_lane() {
        for (token, expect) in [
            ("before", "after\nalways\n"),
            ("after", "before\nalways\n"),
            ("always", "before\nafter\n"),
            ("on-error", "before\nafter\nalways\n"),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let out = dir.path().join("fired.txt");
            let hook = |label: &str| {
                Some(HooksConfig {
                    from_post: false,
                    hooks: Some(vec![HookEntry::Structured(StructuredHook {
                        cmd: format!("printf '{label}\\n' >> {}", out.display()),
                        ..Default::default()
                    })]),
                    post: None,
                })
            };
            let config = Config {
                before: hook("before"),
                after: hook("after"),
                always: hook("always"),
                ..Default::default()
            };
            let ctx = Context::new(
                config.clone(),
                ContextOptions {
                    skip_stages: vec![token.to_string()],
                    ..ContextOptions::default()
                },
            );
            let log = StageLogger::new("test", Verbosity::Quiet);
            run_root_before_hooks(&ctx, &config, false, &log).expect("before lane");
            run_root_after_hooks(&ctx, &config, false, &log).expect("after lane");
            finish_with_always_hooks(&ctx, Ok(()), &log).expect("always lane");
            let fired = std::fs::read_to_string(&out).unwrap_or_default();
            assert_eq!(
                fired, expect,
                "--skip={token} must suppress exactly its own lane, got {fired:?}"
            );
        }
    }

    /// `--skip=always` passes the outcome through untouched on the failure
    /// path too: suppressing the teardown lane must not change what the run
    /// exits with.
    #[test]
    #[cfg(unix)]
    fn skip_always_preserves_the_failure_outcome() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("fired.txt");
        let mut ctx = ctx_with_always(format!("printf 'teardown\\n' >> {}", out.display()));
        ctx.options.skip_stages = vec!["always".to_string()];
        let log = StageLogger::new("test", Verbosity::Quiet);
        let err = finish_with_always_hooks(&ctx, Err(anyhow::anyhow!("publish failed: 502")), &log)
            .expect_err("the pipeline error must survive a skipped teardown lane");
        assert!(format!("{err:#}").contains("publish failed: 502"));
        assert!(
            !out.exists(),
            "--skip=always must suppress the teardown lane on the failure path too"
        );
    }

    /// A run that leaves its after lanes to another leg prints the skip line
    /// only for an after hook it would fire: the root block, or the block
    /// of a crate it selected. Crate `b` has the release; crate `a` holds
    /// the only after hook.
    #[test]
    fn the_after_lane_skip_line_names_only_a_hook_the_run_would_fire() {
        let config: Config = serde_yaml_ng::from_str(
            "project_name: p\ncrates:\n  - name: a\n    path: a\n    after:\n      hooks: [\"exit 3\"]\n  - name: b\n    path: b\n    release:\n      github: { owner: o, name: p }\n",
        )
        .unwrap();
        for (selected, only, printed) in [
            (vec![], None, true),
            (vec!["b".to_string()], None, false),
            (vec![], Some(vec!["b".to_string()]), false),
        ] {
            let mut ctx = Context::new(
                config.clone(),
                ContextOptions {
                    publisher_allowlist: vec!["cargo".to_string()],
                    selected_crates: selected.clone(),
                    ..Default::default()
                },
            );
            let (log, cap) =
                StageLogger::with_capture("release", anodizer_core::log::Verbosity::Normal);
            run_release_after_lanes(&mut ctx, &config, only.as_deref(), false, &log)
                .expect("no after hook runs on a leg that leaves them to another");
            let said = cap
                .all_messages()
                .iter()
                .any(|(_, m)| m == anodizer_core::crate_scope::AFTER_LANES_HELD_RELEASE);
            assert_eq!(said, printed, "--crate {selected:?}, only {only:?}");
        }
    }

    /// A config with neither block is a no-op on both lanes.
    #[test]
    fn root_lanes_without_hooks_are_noops() {
        let config = Config::default();
        let ctx = Context::new(config.clone(), ContextOptions::default());
        let log = StageLogger::new("test", Verbosity::Quiet);
        run_root_before_hooks(&ctx, &config, false, &log).expect("no before block is a no-op");
        run_root_after_hooks(&ctx, &config, false, &log).expect("no after block is a no-op");
    }
}
