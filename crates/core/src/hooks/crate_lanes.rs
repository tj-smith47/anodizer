//! The crate hook lanes, `crates[].before` and `crates[].after`, which fire
//! where the root `before:` and `after:` lanes fire.

use super::{HookRunContext, run_hooks};
use crate::config::{self, HookEntry};
use crate::log::StageLogger;
use anyhow::Result;

/// Which crate hook lane ([`BeforeCrateStage`], or
/// [`run_crate_lifecycle_lane`] outside a pipeline) to run.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CrateLifecycleKind {
    /// `crates[].before`: fires where the root `before:` lane fires, after
    /// the version and tag are anchored and before the build.
    Before,
    /// `crates[].after`: fires where the root `after:` lane fires, on the
    /// run that publishes the GitHub release, after that run's publishers.
    After,
}

impl CrateLifecycleKind {
    /// Stage name and hook label. The same labels as the root `before:` /
    /// `after:` lanes, so one `--skip=before` / `--skip=after` turns off
    /// both levels and the log lines read alike.
    pub fn label(self) -> &'static str {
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
/// at the head of a pipeline that builds or packages: a full release,
/// `--snapshot`, `--split`, `--merge`, `--prepare` and each rebuild of the
/// determinism harness. Each crate's hooks render in its own scope
/// (`CrateName`, and its own `Version` / `Tag` when the crates tag
/// separately).
///
/// A `--publish-only` run builds nothing and runs no `before` lane, root or
/// crate.
///
/// A config with no `crates[].before` block is a no-op. Honors
/// `--skip=before`.
pub struct BeforeCrateStage;

impl crate::stage::Stage for BeforeCrateStage {
    fn name(&self) -> &str {
        "before"
    }

    fn run(&self, ctx: &mut crate::context::Context) -> Result<()> {
        let log = ctx.logger("before");
        let dry_run = ctx.is_dry_run();
        run_crate_lifecycle_lane(ctx, CrateLifecycleKind::Before, None, dry_run, &log)
    }
}

/// Run `kind`'s crate hooks for every selected crate that declares the
/// block, each in the crate's own scope through `with_hook_crate_scope`.
///
/// `only` narrows the selected crates to the named ones (a `--publish-only`
/// run passes the crates its dist carries); `None` runs every selected
/// crate. A non-empty `ctx.options.selected_crates` (`--crate`) restricts
/// the set either way. Returns at once under `--skip=<label>`.
///
/// A failed `before` hook stops the run at once: the build would read what
/// the hook did not write. A failed `after` hook stops only its own crate's
/// list; every other crate's `after` hooks still run, and the error names
/// each crate whose hooks failed.
pub fn run_crate_lifecycle_lane(
    ctx: &mut crate::context::Context,
    kind: CrateLifecycleKind,
    only: Option<&[String]>,
    dry_run: bool,
    log: &StageLogger,
) -> Result<()> {
    if ctx.should_skip(kind.label()) {
        return Ok(());
    }
    run_per_crate_lifecycle_with_resolver(
        ctx,
        kind,
        only,
        dry_run,
        log,
        &crate::crate_scope::resolve_crate_tag,
    )
}

/// [`run_crate_lifecycle_lane`] with an injectable tag resolver, so tests
/// exercise the per-crate scoping without a git fixture.
pub(super) fn run_per_crate_lifecycle_with_resolver(
    ctx: &mut crate::context::Context,
    kind: CrateLifecycleKind,
    only: Option<&[String]>,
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
        .filter(|c| only.is_none_or(|names| names.iter().any(|n| n == &c.name)))
        .filter_map(|c| {
            kind.block(c).and_then(|b| {
                b.hooks.as_ref().filter(|h| !h.is_empty()).map(|h| {
                    let key = ctx.config.crate_block_hook_key(&c.name, label, b);
                    (c.clone(), h.clone(), key)
                })
            })
        })
        .collect();

    let mut failed: Vec<String> = Vec::new();
    for (crate_cfg, hooks, key) in pending {
        let outcome = with_hook_crate_scope(ctx, &crate_cfg, resolve_tag, |ctx| {
            run_hooks(
                &hooks,
                label,
                &key,
                HookRunContext::new(dry_run, log, Some(ctx.template_vars())),
            )
        });
        match outcome {
            Ok(()) => {}
            Err(e) if kind == CrateLifecycleKind::Before => return Err(e),
            Err(e) => failed.push(format!("crate '{}': {e:#}", crate_cfg.name)),
        }
    }
    match failed.len() {
        0 => Ok(()),
        1 => Err(anyhow::anyhow!(failed.remove(0))),
        n => Err(anyhow::anyhow!(
            "the {label} hooks of {} failed:\n  {}",
            crate::text::count_noun(n, "crate", "crates"),
            failed.join("\n  ")
        )),
    }
}

/// Run a crate's hooks in its own scope: the crate's name as `ProjectName`,
/// `Name` and `CrateName`, its own `Tag` and the tag variables derived from
/// it. A real run reads the version from that tag; a snapshot or a nightly
/// keeps the run's synthesized version, as every other stage of that run
/// does. A snapshot of a crate with no tag yet sets only the names.
pub(super) fn with_hook_crate_scope<T>(
    ctx: &mut crate::context::Context,
    crate_cfg: &crate::config::CrateConfig,
    resolve_tag: &dyn Fn(&crate::context::Context, &crate::config::CrateConfig) -> Option<String>,
    body: impl FnOnce(&mut crate::context::Context) -> Result<T>,
) -> Result<T> {
    if !ctx.is_snapshot() && !ctx.is_nightly() {
        return crate::crate_scope::with_crate_scope(ctx, crate_cfg, resolve_tag, body);
    }
    let tag = if crate::crate_scope::crates_tagged_separately(ctx) {
        resolve_tag(ctx, crate_cfg)
    } else {
        None
    };
    let mut scope =
        crate::crate_scope::CrateScope::keeping_run_version(ctx, crate_cfg, tag.as_deref());
    body(&mut scope)
}
