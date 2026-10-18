//! A crate's own template scope: the variables a separately tagged crate's
//! artifacts, packages, URLs and messages render under, and the guard that
//! puts the run's own values back.
//!
//! A run releasing several crates tagged separately (a per-crate workspace,
//! several independent-version tags at HEAD) resolves one run-wide `Tag`,
//! `Version` and `ProjectName` from the first crate.
//! [`Context::populate_git_vars`] cannot know which crate a template is
//! rendered for, so every stage and publisher that renders for one crate
//! enters that crate's scope ([`with_own_crate_scope`], [`crate_scoped_vars`],
//! [`for_each_artifact_crate`], [`with_artifacts_crate_scope`],
//! [`with_crate_scope`]) and the release stage anchors each crate's release
//! through [`CrateScope::anchor`]. The scope sets every variable the crate's
//! release tag sets ([`crate::release_tag::crate_tag_vars`], the same
//! function the release stage's anchor applies), the crate's name and its
//! release URL, and [`CrateScope`] restores the run's own values when it is
//! dropped, so no crate's values outlive its scope.

use std::collections::HashSet;
use std::ops::{Deref, DerefMut};

use anyhow::{Context as _, Result};

use crate::config::CrateConfig;
use crate::context::Context;
use crate::log::StageLogger;

mod ownership;
pub use ownership::*;
mod workspace_skip;
pub use workspace_skip::*;

/// The name variables a crate's scope sets to the crate's name, so a default
/// template naming `{{ ProjectName }}` or `{{ CrateName }}` is distinct per
/// crate.
const NAME_VARS: &[&str] = &["ProjectName", "Name", "CrateName"];

/// Every variable a crate's scope may set, restored when the scope ends:
/// [`CRATE_TAG_VARS`](crate::release_tag::CRATE_TAG_VARS), the
/// [`NAME_VARS`] and `ReleaseURL`.
pub fn crate_scoped_var_names() -> Vec<&'static str> {
    let mut names: Vec<&'static str> = crate::release_tag::CRATE_TAG_VARS.to_vec();
    names.extend_from_slice(NAME_VARS);
    names.push("ReleaseURL");
    names
}

/// The variables `crate_cfg`'s own scope sets under its release `tag`, each
/// with its value or `None` to unset it: everything the crate's release tag
/// sets ([`crate::release_tag::crate_tag_vars`]), the crate's name as
/// `ProjectName`, `Name` and `CrateName`, and its recorded release URL
/// ([`crate::context::StageOutputs::crate_release_urls`]) as `ReleaseURL`.
///
/// Where the tag sets no version (a snapshot or nightly run, a tag outside
/// the crate's family) the version variables are read from the tag's text.
///
/// # Errors
///
/// The tag spells no version: a per-crate emission must get its own
/// version, and falling back to the first crate's would stamp the wrong
/// version or URL.
pub fn crate_template_overrides(
    ctx: &Context,
    crate_cfg: &CrateConfig,
    tag: &str,
) -> Result<Vec<(&'static str, Option<String>)>> {
    let name = crate_cfg.name.as_str();
    let key = (name.to_string(), tag.to_string());
    let cached = ctx
        .stage_outputs
        .crate_tag_vars_cache
        .lock()
        .ok()
        .and_then(|cache| cache.get(&key).cloned());
    let (mut vars, has_version) = match cached {
        Some(hit) => hit,
        None => {
            let fresh = crate::release_tag::crate_tag_vars(ctx, crate_cfg, tag, None);
            if let Ok(mut cache) = ctx.stage_outputs.crate_tag_vars_cache.lock() {
                cache.insert(key, fresh.clone());
            }
            fresh
        }
    };
    if !has_version {
        let semver = crate::git::parse_semver_tag(tag).with_context(|| {
            format!("crate '{name}': release tag '{tag}' is not a parseable semver version")
        })?;
        vars.extend(
            crate::context::tag_version_pairs(&semver, tag)
                .into_iter()
                .map(|(k, v)| (k, Some(v))),
        );
    }
    vars.extend(crate_identity_vars(ctx, crate_cfg, NAME_VARS));
    Ok(vars)
}

/// The name variables `names` set to `crate_cfg`'s name, and its recorded
/// release URL ([`crate::context::StageOutputs::crate_release_urls`]) as
/// `ReleaseURL`. When the crates tag separately a crate with no recorded
/// URL (no `release:` block, or a skipped release) has no `ReleaseURL`: the
/// run-wide one names another crate's release.
fn crate_identity_vars(
    ctx: &Context,
    crate_cfg: &CrateConfig,
    names: &[&'static str],
) -> Vec<(&'static str, Option<String>)> {
    let mut vars: Vec<(&'static str, Option<String>)> = names
        .iter()
        .map(|key| (*key, Some(crate_cfg.name.clone())))
        .collect();
    match ctx.stage_outputs.crate_release_urls.get(&crate_cfg.name) {
        Some(url) => vars.push(("ReleaseURL", Some(url.clone()))),
        None if crates_tagged_separately(ctx) => vars.push(("ReleaseURL", None)),
        None => {}
    }
    vars
}

/// Resolve the tag a crate publishes under for the release currently scoped
/// on `ctx`, monorepo prefix stripped. Returns `None` when no tag matches;
/// callers treat that as a fail-loud error for an emission-enabled crate
/// (never a silent fall-back to the first crate's vars).
///
/// Resolution order:
///
/// 0. The tag the run already knows for the crate
///    ([`known_tag_for_crate`](crate::release_tag::known_tag_for_crate)): its
///    declared tag, or its family's tag at HEAD, as written.
/// 1. The crate's `tag_template` rendered against its planned version
///    ([`Context::planned_crate_versions`]) — a tag that does not exist yet,
///    on a tree whose release will create it.
/// 2. The crate's `tag_template` rendered against the context's CURRENT
///    version, when a tag by that name exists. This is the tag being
///    released, which is not always the newest one: re-publishing an older
///    tag (the `workflow_dispatch` recovery flow) scopes `ctx` to that older
///    version while newer tags exist in the repo.
/// 3. Otherwise the latest tag matching the template — the independent-version
///    case, where the crate's own version legitimately differs from the
///    context's.
///
/// Honors `--project-root` so tag discovery targets the release repo rather
/// than the process cwd.
pub fn resolve_crate_tag(ctx: &Context, crate_cfg: &CrateConfig) -> Option<String> {
    let monorepo_prefix = ctx.config.monorepo_tag_prefix();
    if let Some(known) = crate::release_tag::known_tag_for_crate(ctx, crate_cfg) {
        return Some(match monorepo_prefix {
            Some(prefix) => crate::git::strip_monorepo_prefix(&known, prefix).to_string(),
            None => known,
        });
    }
    if let Some(version) = ctx.planned_crate_versions.get(&crate_cfg.name) {
        let template = crate_cfg.tag_family_template();
        // The family template defines the tag, so it cannot read one.
        return ctx
            .render_template_for_version(&template, version, "")
            .ok()
            .filter(|rendered| rendered != &template);
    }
    let repo = ctx
        .options
        .project_root
        .clone()
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    if let Some(tag) = tag_for_current_version(ctx, crate_cfg, &repo, monorepo_prefix) {
        return Some(tag);
    }
    let tag = crate::git::find_latest_tag_matching_with_prefix_in(
        &repo,
        &crate_cfg.tag_family_template(),
        ctx.config.git.as_ref(),
        Some(ctx.template_vars()),
        monorepo_prefix,
    )
    .ok()
    .flatten()?;
    let stripped = match monorepo_prefix {
        Some(prefix) => crate::git::strip_monorepo_prefix(&tag, prefix).to_string(),
        None => tag,
    };
    Some(stripped)
}

/// The crate's `tag_template` rendered against the context's current version,
/// returned only when such a tag actually exists in `repo`.
///
/// A template that renders to a literal (no `Version` placeholder) is
/// rejected: it would match on every release and tie the crate to one tag.
fn tag_for_current_version(
    ctx: &Context,
    crate_cfg: &CrateConfig,
    repo: &std::path::Path,
    monorepo_prefix: Option<&str>,
) -> Option<String> {
    let template = crate_cfg.tag_family_template();
    let rendered = ctx.render_template(&template).ok()?;
    if rendered == template {
        return None;
    }
    let candidate = match monorepo_prefix {
        Some(prefix) => format!("{prefix}{rendered}"),
        None => rendered.clone(),
    };
    let exists = crate::git::list_tags_with_prefix(repo, &candidate)
        .ok()?
        .iter()
        .any(|t| t == &candidate);
    exists.then_some(rendered)
}

/// Diagnostic for a crate whose `tag_template` matched no tag. The message
/// distinguishes a repo with ZERO tags (a state anodizer's own rollback / a
/// fresh or shallow clone manufactures — the template could never match, so
/// remedies matter more than the template) from a repo whose tags simply
/// don't match the template (where the template value and a sample of the
/// nearest existing tags are what the operator needs).
///
/// `selected_for` names the feature that demanded a per-crate version
/// ("version-sync/binstall", "a per-crate emission", …) so each call site
/// keeps its context while the diagnosis wording stays in one place.
pub fn no_matching_tag_error(ctx: &Context, crate_cfg: &CrateConfig, selected_for: &str) -> String {
    let repo = ctx
        .options
        .project_root
        .clone()
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let existing = crate::git::list_tags_with_prefix(&repo, "").unwrap_or_default();
    if existing.is_empty() {
        format!(
            "crate '{}' is selected for {selected_for} but has no release tag matching its \
             tag_template '{}': the repository has no git tags at all (likely a fresh clone \
             with no tags fetched, a shallow checkout, or tags deleted by a rollback/re-cut); \
             run `git fetch --tags`, create a release tag, or use --snapshot (local build) \
             or --nightly (synthesized version) which need no tag",
            crate_cfg.name,
            crate_cfg.tag_family_template()
        )
    } else {
        let sample = existing
            .iter()
            .take(5)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "crate '{}' is selected for {selected_for} but has no release tag matching its \
             tag_template '{}'; cannot derive its version (nearest existing tags: {sample})",
            crate_cfg.name,
            crate_cfg.tag_family_template()
        )
    }
}

/// Restore template vars to the values captured before a scope set them
/// (`None`: the variable was unset).
fn restore_var_overrides(ctx: &mut Context, saved: Vec<(&'static str, Option<String>)>) {
    for (key, prior) in saved {
        match prior {
            Some(value) => ctx.template_vars_mut().set(key, &value),
            None => {
                ctx.template_vars_mut().unset(key);
            }
        }
    }
}

/// A crate's template scope on a context: the crate's variables are set
/// while it lives, and the values the context had before are put back when
/// it is dropped, whether the code it wraps returned, failed or panicked.
/// The context is reached through the scope (`&mut *scope`).
pub struct CrateScope<'a> {
    ctx: &'a mut Context,
    saved: Vec<(&'static str, Option<String>)>,
}

impl<'a> CrateScope<'a> {
    /// Enter `crate_cfg`'s own scope under its release `tag`
    /// ([`crate_template_overrides`]).
    ///
    /// # Errors
    ///
    /// The tag spells no version.
    pub fn enter(ctx: &'a mut Context, crate_cfg: &CrateConfig, tag: &str) -> Result<Self> {
        let overrides = crate_template_overrides(ctx, crate_cfg, tag)?;
        Ok(Self::apply(ctx, overrides))
    }

    /// Anchor the release stage's variables to `crate_cfg`'s release `tag`
    /// ([`crate::release_tag::crate_tag_vars`]) and its recorded release URL
    /// until the scope is dropped. The name variables follow every other
    /// scope: each one is the crate's name when the crates tag separately
    /// ([`crates_tagged_separately`]), else `CrateName` alone is, and
    /// `ProjectName` keeps the project's name.
    pub fn anchor(
        ctx: &'a mut Context,
        crate_cfg: &CrateConfig,
        tag: &str,
        log: &StageLogger,
    ) -> Self {
        let (mut vars, _) = crate::release_tag::crate_tag_vars(ctx, crate_cfg, tag, Some(log));
        let names: &[&'static str] = if crates_tagged_separately(ctx) {
            NAME_VARS
        } else {
            &["CrateName"]
        };
        vars.extend(crate_identity_vars(ctx, crate_cfg, names));
        Self::apply(ctx, vars)
    }

    /// A scope that sets each of `overrides` (`None` unsets it) and restores
    /// the values the context had before when dropped, for a render that
    /// stamps stand-in values (a version sentinel, the version that named
    /// the built artifacts).
    pub fn overriding(
        ctx: &'a mut Context,
        overrides: Vec<(&'static str, Option<String>)>,
    ) -> Self {
        Self::apply(ctx, overrides)
    }

    /// A scope that sets only `CrateName`: the crates share one version, so
    /// the run's own tag and version are already this crate's.
    pub fn named(ctx: &'a mut Context, crate_name: &str) -> Self {
        Self::apply(ctx, vec![("CrateName", Some(crate_name.to_string()))])
    }

    /// A scope that sets nothing and restores nothing.
    pub fn unchanged(ctx: &'a mut Context) -> Self {
        Self {
            ctx,
            saved: Vec::new(),
        }
    }

    fn apply(ctx: &'a mut Context, overrides: Vec<(&'static str, Option<String>)>) -> Self {
        let mut saved: Vec<(&'static str, Option<String>)> = Vec::new();
        let mut seen: HashSet<&'static str> = HashSet::new();
        let keys = crate_scoped_var_names()
            .into_iter()
            .chain(overrides.iter().map(|(k, _)| *k));
        for key in keys {
            if seen.insert(key) {
                saved.push((key, ctx.template_vars().get(key).cloned()));
            }
        }
        for (key, value) in overrides {
            match value {
                Some(v) => ctx.template_vars_mut().set(key, &v),
                None => {
                    ctx.template_vars_mut().unset(key);
                }
            }
        }
        Self { ctx, saved }
    }
}

impl Deref for CrateScope<'_> {
    type Target = Context;
    fn deref(&self) -> &Context {
        self.ctx
    }
}

impl DerefMut for CrateScope<'_> {
    fn deref_mut(&mut self) -> &mut Context {
        self.ctx
    }
}

impl Drop for CrateScope<'_> {
    fn drop(&mut self) {
        restore_var_overrides(self.ctx, std::mem::take(&mut self.saved));
    }
}

/// Re-scope `ctx`'s template vars to `crate_cfg` for the duration of `body`,
/// then restore them, even if `body` errors. The tag is resolved via
/// `resolve_tag` (production passes [`resolve_crate_tag`]; tests inject a
/// fixed-tag closure).
///
/// Fails loud when the crate has no resolvable tag or an unparseable one: a
/// per-crate emission stamped with the wrong version ships a broken,
/// hard-to-spot artifact, so the error is reported for this crate; falling
/// back to the first crate's vars would hide it.
pub fn with_crate_scope<T>(
    ctx: &mut Context,
    crate_cfg: &CrateConfig,
    resolve_tag: &dyn Fn(&Context, &CrateConfig) -> Option<String>,
    body: impl FnOnce(&mut Context) -> Result<T>,
) -> Result<T> {
    let tag = resolve_tag(ctx, crate_cfg)
        .with_context(|| no_matching_tag_error(ctx, crate_cfg, "a per-crate emission"))?;
    let mut scope = CrateScope::enter(ctx, crate_cfg, &tag)?;
    body(&mut scope)
}

/// Whether the run's crates tag their own versions: more than one crate in
/// the universe, under more than one tag family. A single crate and a
/// lockstep workspace share one version and one tag, so their per-artifact
/// templates render in the root scope.
pub fn crates_tagged_separately(ctx: &Context) -> bool {
    ctx.config.crates_tag_separately()
}

/// Whether the repository's crates tag their own versions: more than one
/// crate in [`crate::config::Config::repository_universe`], under more than
/// one tag family. [`crates_tagged_separately`] asks the same of the run's
/// universe, which a workspace overlay narrows.
fn repository_tagged_separately(ctx: &Context) -> bool {
    let repository = ctx.config.repository_universe();
    let mut families: Vec<String> = repository.iter().map(|c| c.tag_family_template()).collect();
    families.sort();
    families.dedup();
    repository.len() > 1 && families.len() > 1
}

/// One crate's publish pass: in a run whose crates tag separately and that
/// releases more than one of them, every publishing stage runs once per crate
/// ([`for_each_publish_pass`]), so each publisher row records the work of one
/// crate and `tag rollback` of that crate's tag can unwind it alone.
#[derive(Debug, Clone)]
pub struct PublishPass {
    /// The crate this pass publishes.
    pub crate_name: String,
    /// The run's crate selection, which the pass narrows to `crate_name`.
    pub run_selection: Vec<String>,
    /// Every artifact the run registered, the ones the pass sets aside
    /// included, so a repository-level entry finds the crate whose
    /// artifacts it packs ([`packing_entry_owner`]) in every pass.
    pub run_artifacts: Vec<crate::artifact::Artifact>,
}

/// The crates a publishing stage runs a pass for, in dependency order:
/// every selected crate holding its own release tag, when the crates tag
/// separately and at least two of them hold one. Empty when the stage runs
/// once, as it does for a single crate, a lockstep workspace, and inside a
/// pass already.
pub fn publish_pass_crates(ctx: &Context) -> Vec<String> {
    if ctx.publish_pass.is_some() || !crates_tagged_separately(ctx) {
        return Vec::new();
    }
    let items = publish_pass_candidates(ctx);
    if items.len() < 2 {
        return Vec::new();
    }
    crate::util::topological_sort(&items)
}

/// Every selected crate holding its own release tag, with its
/// `depends_on`: the crates this run releases when they tag separately.
fn publish_pass_candidates(ctx: &Context) -> Vec<(String, Vec<String>)> {
    ctx.config
        .selected_crates(&ctx.options.selected_crates)
        .into_iter()
        .filter(|c| crate::release_tag::known_tag_for_crate(ctx, c).is_some())
        .map(|c| (c.name.clone(), c.depends_on.clone().unwrap_or_default()))
        .collect()
}

/// The crate the publish pass in progress publishes, `None` outside a pass.
pub fn publish_pass_crate(ctx: &Context) -> Option<String> {
    ctx.publish_pass.as_ref().map(|p| p.crate_name.clone())
}

/// The run's crate selection, which a publish pass narrows: the record of
/// the run (its tags, its run directory) names every crate the run
/// releases, whichever pass writes it.
pub fn run_selection(ctx: &Context) -> &[String] {
    ctx.publish_pass
        .as_ref()
        .map_or(&ctx.options.selected_crates, |p| &p.run_selection)
}

/// Run `body` once per crate of [`publish_pass_crates`], each time in that
/// crate's own scope ([`own_crate_scope`]) with the selection narrowed to
/// it and the artifacts to the ones it owns, or once as it is when there is
/// no pass to run. Every pass, and the single run of a release of one
/// separately tagged crate ([`sole_released_crate`]), reads the `skip:`
/// list of the workspace declaring its crate and runs in that crate's own
/// scope, so a gate reading `CrateName` or `Version` sees the released
/// crate whether or not a pass runs. A top-level entry a publisher renders in a pass (a
/// top-level cask, an `aur_sources` entry, an upload) reads the version of
/// the crate the pass publishes. An artifact owned by no
/// crate of the passes goes with the first pass, so it is published once.
/// The scope, the selection and the artifacts are restored after every
/// pass, and the first error ends the loop.
///
/// # Errors
///
/// The first error `body` returns.
pub fn for_each_publish_pass(
    ctx: &mut Context,
    mut body: impl FnMut(&mut Context) -> Result<()>,
) -> Result<()> {
    let crates = publish_pass_crates(ctx);
    if crates.is_empty() {
        return match sole_released_crate(ctx) {
            Some(only) => with_workspace_skip(ctx, &only, |ctx| {
                own_crate_scope(ctx, &only).and_then(|mut scope| body(&mut scope))
            }),
            None => body(ctx),
        };
    }
    let run_selection = ctx.options.selected_crates.clone();
    let run_artifacts = ctx.artifacts.all().to_vec();
    for (index, crate_name) in crates.iter().enumerate() {
        let aside = ctx.artifacts.set_aside(|a| {
            a.crate_name != *crate_name && (index > 0 || crates.contains(&a.crate_name))
        });
        ctx.options.selected_crates = vec![crate_name.clone()];
        ctx.publish_pass = Some(PublishPass {
            crate_name: crate_name.clone(),
            run_selection: run_selection.clone(),
            run_artifacts: run_artifacts.clone(),
        });
        // The workspace declaring the crate skips its stages and publishers
        // for this pass alone, as `--workspace` would for the whole run.
        let result = with_workspace_skip(ctx, crate_name, |ctx| {
            own_crate_scope(ctx, crate_name).and_then(|mut scope| body(&mut scope))
        });
        ctx.artifacts.restore(aside);
        ctx.options.selected_crates = run_selection.clone();
        ctx.publish_pass = None;
        result?;
    }
    Ok(())
}

/// `ctx`'s template variables in `crate_name`'s own scope
/// ([`crate_template_overrides`]), for a template rendered per artifact from
/// a `&Context`: a copy of the root variables with `CrateName` set when the
/// crates do not tag separately ([`crates_tagged_separately`]) or the
/// artifact belongs to no configured crate.
///
/// # Errors
///
/// The crate has no resolvable tag ([`resolve_crate_tag`]) or its tag is
/// not a version; rendering under the first crate's tag would put the
/// artifact under another crate's release.
pub fn crate_scoped_vars(ctx: &Context, crate_name: &str) -> Result<crate::template::TemplateVars> {
    let mut vars = ctx.template_vars().clone();
    vars.set("CrateName", crate_name);
    if !crates_tagged_separately(ctx) {
        return Ok(vars);
    }
    let Some(crate_cfg) = ctx.config.find_crate(crate_name) else {
        return Ok(vars);
    };
    let Some(tag) = own_scope_tag(ctx, crate_cfg)? else {
        return Ok(vars);
    };
    crate_vars_for_tag(ctx, crate_cfg, &tag)
}

/// [`crate_scoped_vars`] for a crate that may have no tag, as
/// [`own_crate_scope_if_tagged`] scopes one: a crate with no release tag (a
/// library no tag names, a crate this run does not release) takes the run's
/// values with its `CrateName`, where [`crate_scoped_vars`] stops a real run.
///
/// # Errors
///
/// The crate's tag is not a version.
pub fn crate_scoped_vars_if_tagged(
    ctx: &Context,
    crate_name: &str,
) -> Result<crate::template::TemplateVars> {
    let mut vars = ctx.template_vars().clone();
    vars.set("CrateName", crate_name);
    if !crates_tagged_separately(ctx) || ctx.is_snapshot() || ctx.is_nightly() {
        return Ok(vars);
    }
    let Some(crate_cfg) = ctx.config.find_crate(crate_name) else {
        return Ok(vars);
    };
    match resolve_crate_tag(ctx, crate_cfg) {
        Some(tag) => crate_vars_for_tag(ctx, crate_cfg, &tag),
        None => Ok(vars),
    }
}

/// The variables a root hook (`before:`, `after:`, `always:`, `on_error:`)
/// renders with: the run's own, with the version and tag variables of the
/// crate the hook reports ([`root_hook_crate`]) when the crates tag
/// separately. `ProjectName` and `Name` stay the run's, so a hook prints the
/// same project name under `release` and `release --crate`. `ReleaseURL` is
/// always defined: the reported crate's recorded release URL, else empty (a
/// `before:` hook, a run that released nothing, a skipped release).
///
/// # Errors
///
/// The reported crate's tag is not a version.
pub fn release_owner_vars(ctx: &Context) -> Result<crate::template::TemplateVars> {
    let root = ctx.template_vars();
    let mut vars = match root_hook_crate(ctx) {
        Some(owner) => {
            let mut vars = crate_scoped_vars_if_tagged(ctx, &owner)?;
            for key in ["ProjectName", "Name"] {
                match root.get(key) {
                    Some(value) => vars.set(key, value),
                    None => {
                        vars.unset(key);
                    }
                }
            }
            vars
        }
        None => {
            let mut vars = root.clone();
            // The run's own URL is a crate's URL when the crates tag
            // separately, and no crate this run released owns it here.
            if crates_tagged_separately(ctx) {
                vars.set("ReleaseURL", "");
            }
            vars
        }
    };
    if vars.get("ReleaseURL").is_none() {
        vars.set("ReleaseURL", "");
    }
    Ok(vars)
}

/// Why the release stage skips `crate_name`'s release, read from the config
/// alone so a step that runs before the stage (the `before:` hooks, the
/// prepublish guard) and one that runs after it agree: the crate's workspace
/// lists `release` or `github-release` in its `skip:`, its `release.skip`
/// renders truthy in its own scope, or a nightly run sets
/// `nightly.publish_release: false`. The lines are the stage's own. `None`
/// for a crate with no `release:` block and for a skip that does not render.
pub fn release_skipped_by_config(ctx: &Context, crate_name: &str) -> Option<String> {
    if let Some(reason) = ["release", "github-release"]
        .iter()
        .find_map(|stage| ctx.workspace_skip_reason(crate_name, stage))
    {
        return Some(reason);
    }
    let release = ctx.config.find_crate(crate_name)?.release.as_ref()?;
    if let Some(skip) = release.skip.as_ref() {
        // A literal `skip: true` needs no scope; a template that cannot get
        // one (a crate with no release tag) reads as not skipped.
        let vars = crate_scoped_vars(ctx, crate_name);
        if skip
            .try_evaluates_to_true(|t| match &vars {
                Ok(vars) => crate::template::render(t, vars),
                Err(e) => Err(anyhow::anyhow!("{e:#}")),
            })
            .unwrap_or(false)
        {
            return Some(format!("release skipped for crate '{crate_name}'"));
        }
    }
    (ctx.is_nightly() && ctx.config.nightly.as_ref().and_then(|n| n.publish_release) == Some(false))
        .then(|| {
            format!("release skipped for crate '{crate_name}' (nightly.publish_release: false)")
        })
}

/// The crate a root hook reports when the crates tag separately: among the
/// selected crates holding their own release tag whose release this run
/// does not skip ([`release_skipped_by_config`], read before the release
/// stage runs as well as after it),
/// the release owner ([`crate::config::Config::release_owner_crate_name`])
/// when it is one of them, else the first of them with a `release:` block
/// in repository order, else the first of them. `None` when the crates
/// share one version, or the run releases none of them: the hook then reads
/// the run's own variables.
pub fn root_hook_crate(ctx: &Context) -> Option<String> {
    if !crates_tagged_separately(ctx) {
        return None;
    }
    let released: Vec<String> = publish_pass_candidates(ctx)
        .into_iter()
        .map(|(name, _)| name)
        .filter(|c| {
            !ctx.stage_outputs.release_skipped_crates.contains(c)
                && release_skipped_by_config(ctx, c).is_none()
        })
        .collect();
    let owner = ctx.config.release_owner_crate_name();
    if released.iter().any(|c| c == owner) {
        return Some(owner.to_string());
    }
    ctx.config
        .repository_universe()
        .iter()
        .filter(|c| c.release.is_some())
        .map(|c| c.name.clone())
        .find(|c| released.contains(c))
        .or_else(|| released.into_iter().next())
}

/// The version `crate_name`'s artifacts and packages were stamped with:
/// `Version` in the crate's own scope ([`crate_scoped_vars`]), its tag's
/// version when the crates tag separately, else the run's, which in a
/// snapshot or nightly run is the synthesized version. A check that compares
/// a built artifact with what its config renders reads the version here, so
/// it agrees with the stage that built it in every config mode.
///
/// # Errors
///
/// The crate has no resolvable tag, or its tag is not a version.
pub fn crate_artifact_version(ctx: &Context, crate_name: &str) -> Result<String> {
    Ok(crate_scoped_vars(ctx, crate_name)?
        .get("Version")
        .cloned()
        .unwrap_or_default())
}

/// `ctx`'s template variables with `crate_cfg`'s scope for `tag` applied
/// ([`crate_template_overrides`]).
///
/// # Errors
///
/// The tag is not a version.
pub fn crate_vars_for_tag(
    ctx: &Context,
    crate_cfg: &CrateConfig,
    tag: &str,
) -> Result<crate::template::TemplateVars> {
    let mut vars = ctx.template_vars().clone();
    for (key, value) in crate_template_overrides(ctx, crate_cfg, tag)? {
        match value {
            Some(v) => vars.set(key, &v),
            None => {
                vars.unset(key);
            }
        }
    }
    Ok(vars)
}

/// Run `body` with `crate_name`'s own tag scope on `ctx` when the crates
/// tag separately ([`crates_tagged_separately`]) and the crate is
/// configured, else in the scope `ctx` already has; the scope is restored
/// whether `body` succeeds or fails.
///
/// # Errors
///
/// The crate has no resolvable tag, its tag is not a version, or `body`
/// fails.
pub fn with_own_crate_scope<T>(
    ctx: &mut Context,
    crate_name: &str,
    body: impl FnOnce(&mut Context) -> Result<T>,
) -> Result<T> {
    let mut scope = own_crate_scope(ctx, crate_name)?;
    body(&mut scope)
}

/// `crate_name`'s own tag scope on `ctx` as a guard, for a loop body that
/// renders for one crate (`let mut scope = own_crate_scope(ctx, name)?;
/// let ctx = &mut *scope;`): the crate's variables when the crates tag
/// separately ([`crates_tagged_separately`]) and the crate is configured,
/// else the scope `ctx` already has with `CrateName` set to the crate.
/// Dropping the guard restores the run's own values.
///
/// # Errors
///
/// The crate has no resolvable tag, or its tag is not a version.
pub fn own_crate_scope<'a>(ctx: &'a mut Context, crate_name: &str) -> Result<CrateScope<'a>> {
    if !crates_tagged_separately(ctx) {
        return Ok(CrateScope::named(ctx, crate_name));
    }
    let Some(crate_cfg) = ctx.config.find_crate(crate_name).cloned() else {
        return Ok(CrateScope::named(ctx, crate_name));
    };
    let Some(tag) = own_scope_tag(ctx, &crate_cfg)? else {
        return Ok(CrateScope::named(ctx, crate_name));
    };
    CrateScope::enter(ctx, &crate_cfg, &tag)
}

/// [`own_crate_scope`] for a stage that visits every selected crate, a
/// crate with nothing to release among them (a library no tag names): such a
/// crate takes the run's own values with its `CrateName`, where
/// [`own_crate_scope`] stops a real run.
///
/// # Errors
///
/// The crate's tag is not a version.
pub fn own_crate_scope_if_tagged<'a>(
    ctx: &'a mut Context,
    crate_name: &str,
) -> Result<CrateScope<'a>> {
    if !crates_tagged_separately(ctx) || ctx.is_snapshot() || ctx.is_nightly() {
        return Ok(CrateScope::named(ctx, crate_name));
    }
    let Some(crate_cfg) = ctx.config.find_crate(crate_name).cloned() else {
        return Ok(CrateScope::named(ctx, crate_name));
    };
    match resolve_crate_tag(ctx, &crate_cfg) {
        Some(tag) => CrateScope::enter(ctx, &crate_cfg, &tag),
        None => Ok(CrateScope::named(ctx, crate_name)),
    }
}

/// The one crate every name in `crate_names` is, or `None` when they name
/// no crate or several.
pub fn sole_crate<'a>(crate_names: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    let mut sole: Option<&'a str> = None;
    for name in crate_names {
        match sole {
            None => sole = Some(name),
            Some(seen) if seen == name => {}
            Some(_) => return None,
        }
    }
    sole
}

/// Run `body` for a top-level entry (one not declared under a crate) in the
/// scope of the crate whose artifacts it handles: that crate's own scope
/// ([`with_own_crate_scope`]) when every name in `crate_names` is one crate,
/// else the root scope. An entry whose artifacts belong to several
/// separately tagged crates has no one version to render, so it renders the
/// run's own and `log` warns, naming `what` and the crates.
///
/// # Errors
///
/// The crate has no resolvable tag, or `body` fails.
pub fn with_artifacts_crate_scope<'a, T>(
    ctx: &mut Context,
    crate_names: impl IntoIterator<Item = &'a str>,
    what: &str,
    log: &StageLogger,
    body: impl FnOnce(&mut Context) -> Result<T>,
) -> Result<T> {
    let mut scope = artifacts_crate_scope(ctx, crate_names, what, log)?;
    body(&mut scope)
}

/// The template variables a top-level entry's summary renders under, for a
/// `&Context` render over the artifacts of `crate_names`: one set per
/// distinct crate, in the order the crates first appear, each its own
/// ([`crate_scoped_vars`]), when the crates tag separately
/// ([`crates_tagged_separately`]); else one set, the sole crate's
/// ([`crate_scoped_vars`]) or the run's own.
///
/// # Errors
///
/// A crate has no resolvable tag, or its tag is not a version.
pub fn each_artifact_crate_vars<'a>(
    ctx: &Context,
    crate_names: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<crate::template::TemplateVars>> {
    let mut distinct: Vec<&str> = Vec::new();
    for name in crate_names {
        if !distinct.contains(&name) {
            distinct.push(name);
        }
    }
    if crates_tagged_separately(ctx) && distinct.len() > 1 {
        return distinct
            .into_iter()
            .map(|name| crate_scoped_vars(ctx, name))
            .collect();
    }
    match sole_crate(distinct.iter().copied()) {
        Some(name) => Ok(vec![crate_scoped_vars(ctx, name)?]),
        None => Ok(vec![ctx.template_vars().clone()]),
    }
}

fn warn_several_crates(ctx: &Context, names: &[&str], what: &str, log: &StageLogger) {
    if !crates_tagged_separately(ctx) {
        return;
    }
    let mut distinct: Vec<&str> = names.to_vec();
    distinct.sort_unstable();
    distinct.dedup();
    if distinct.len() > 1 {
        log.warn(&format!(
            "{what} handles artifacts of crates {}, which are tagged separately; \
             it renders under the run's own tag {}",
            distinct.join(", "),
            ctx.template_vars()
                .get("Tag")
                .map(String::as_str)
                .unwrap_or("(none)")
        ));
    }
}

/// [`with_artifacts_crate_scope`] as a guard, for a body with early
/// returns: dropping it restores the run's own values.
///
/// # Errors
///
/// The crate has no resolvable tag, or its tag is not a version.
pub fn artifacts_crate_scope<'s, 'a>(
    ctx: &'s mut Context,
    crate_names: impl IntoIterator<Item = &'a str>,
    what: &str,
    log: &StageLogger,
) -> Result<CrateScope<'s>> {
    let names: Vec<&str> = crate_names.into_iter().collect();
    if let Some(name) = sole_crate(names.iter().copied()) {
        return own_crate_scope(ctx, name);
    }
    warn_several_crates(ctx, &names, what, log);
    Ok(CrateScope::unchanged(ctx))
}

/// The tag a crate's own scope is built from, or `None` for the root scope.
/// A snapshot or nightly run synthesizes one version for every crate, so
/// the root scope is that version; a dry run sends nothing and renders a
/// crate with no tag in the root scope, which
/// [`report_untagged_crates_in_dry_run`] reports at the start of the run.
/// A real run with no tag for the crate is an error.
fn own_scope_tag(ctx: &Context, crate_cfg: &CrateConfig) -> Result<Option<String>> {
    if ctx.is_snapshot() || ctx.is_nightly() {
        return Ok(None);
    }
    match resolve_crate_tag(ctx, crate_cfg) {
        Some(tag) => Ok(Some(tag)),
        None if ctx.is_dry_run() => Ok(None),
        None => anyhow::bail!(
            "{}",
            no_matching_tag_error(ctx, crate_cfg, "a per-crate destination")
        ),
    }
}

/// In a dry run of separately tagged crates, warn for each selected crate
/// that has no release tag, naming the tag and version its artifacts render
/// under instead, and record each warning in
/// [`Context::release_stops`] so the run's summary repeats it: a real run
/// stops on such a crate ([`own_scope_tag`]).
pub fn report_untagged_crates_in_dry_run(ctx: &mut Context, log: &StageLogger) {
    if !ctx.is_dry_run() || ctx.is_snapshot() || ctx.is_nightly() || !crates_tagged_separately(ctx)
    {
        return;
    }
    let selected = ctx.options.selected_crates.clone();
    let crates: Vec<CrateConfig> = ctx
        .config
        .selected_crates(&selected)
        .into_iter()
        .cloned()
        .collect();
    for crate_cfg in &crates {
        if resolve_crate_tag(ctx, crate_cfg).is_some() {
            continue;
        }
        let root = |key: &str| {
            ctx.template_vars()
                .get(key)
                .cloned()
                .unwrap_or_else(|| "(none)".to_string())
        };
        let stop = format!(
            "crate '{}' has no release tag matching its tag_template '{}'; this dry run \
             renders its artifacts under the run's own tag {} and version {}, and a real \
             release would stop here.",
            crate_cfg.name,
            crate_cfg.tag_family_template(),
            root("Tag"),
            root("Version"),
        );
        log.warn(&stop);
        ctx.release_stops.push(stop);
    }
}

/// Run `body` once per crate that owns an artifact, in that crate's own tag
/// scope ([`with_own_crate_scope`]), handing it the crate's name so it
/// publishes only that crate's artifacts, when the crates tag separately
/// ([`crates_tagged_separately`]); otherwise run it once in the root scope
/// with no crate filter. A repository-level publisher (`cloudsmiths:`,
/// `gemfury:`) renders its entry fields and reads `Version` inside `body`,
/// so each crate's packages are named, checked and pruned under its own
/// version. The crates are visited in the order their first artifact was
/// registered; with no artifact at all `body` runs once in the root scope,
/// so an entry's own checks still run.
///
/// # Errors
///
/// A crate owning an artifact has no resolvable tag, or `body` fails; the
/// crates after it are not visited.
pub fn for_each_artifact_crate(
    ctx: &mut Context,
    mut body: impl FnMut(&mut Context, Option<&str>) -> Result<()>,
) -> Result<()> {
    let mut names: Vec<String> = Vec::new();
    for artifact in ctx.artifacts.all() {
        if !names.contains(&artifact.crate_name) {
            names.push(artifact.crate_name.clone());
        }
    }
    if names.is_empty() || !crates_tagged_separately(ctx) {
        return body(ctx, None);
    }
    for name in &names {
        with_own_crate_scope(ctx, name, |ctx| body(ctx, Some(name)))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
